# HexDB Technical Manual

This manual explains what HexDB does, how to use each feature, and how the parts work inside. The [README](README.md) has the short version and the quick start.

Examples use `curl` against `http://localhost:7700` and leave out credentials. Add `-H "Authorization: Bearer <API key>"` to each one.

## Contents

1. [Overview](#1-overview)
2. [Terminology](#2-terminology)
3. [Running HexDB](#3-running-hexdb)
4. [The admin UI](#4-the-admin-ui)
5. [Documents](#5-documents)
6. [Querying](#6-querying)
7. [Full-text search and analyzers](#7-full-text-search-and-analyzers)
8. [GraphQL and gRPC](#8-graphql-and-grpc)
9. [Aggregations](#9-aggregations)
10. [SQL](#10-sql)
11. [Transactions](#11-transactions)
12. [Indexes and the query advisor](#12-indexes-and-the-query-advisor)
13. [Schemas](#13-schemas)
14. [Change data](#14-change-data)
15. [Streams](#15-streams)
16. [Files](#16-files)
17. [Functions, schedules and triggers](#17-functions-schedules-and-triggers)
18. [Plugins](#18-plugins)
19. [Security](#19-security)
20. [Lattices and replication](#20-lattices-and-replication)
21. [Storage internals](#21-storage-internals)
22. [Limits and configuration reference](#22-limits-and-configuration-reference)
23. [Operations](#23-operations)
24. [Drivers](#24-drivers)
25. [FAQ](#25-faq)

---

## 1. Overview

HexDB stores JSON documents in named collections (tessellations) and serves them over HTTP: a REST API, a GraphQL endpoint, a SQL endpoint (queries and deletes), and an admin UI, all from one server binary (`hexdb_api`). A command-line tool (`hexdb`) starts, stops and inspects servers.

What it provides:

| Area | Features |
| --- | --- |
| Data | Documents with generated, time-sortable IDs; replace, merge-patch, delete; bulk writes; upserts; update- and delete-by-filter that refuse to run without a filter; per-document TTLs; idempotency keys; optional versioned schemas, inferred from existing documents and saved to apply now or later; parent links with cascading deletes; a trash and a delete history for every delete, restorable in one step |
| Files | Any binary file, deduplicated, compressed when that helps, encrypted and split across the six vertices; metadata (EXIF, IPTC, XMP, ID3, Vorbis, QuickTime, Matroska, Broadcast WAV, PDF, Office, ...) extracted and searchable; thumbnails; versions with rollback; a trash; resumable uploads; ranged downloads |
| AI | Your own provider and key (Claude, OpenAI, GitHub Models, Azure OpenAI, local OpenAI-compatible servers): AI tags and descriptions for files, AI-chosen video thumbnails, a second opinion from the index advisor; token estimates, usage per feature and a monthly budget |
| Configuration | Lattice-wide settings in the admin UI and `hexdb config`: encrypted, versioned, audited, checked on every hex, with rollback and write-only secrets |
| Reading | A JSON filter language, sorting, cursor and offset paging, counts, aggregations, full-text search with analyzers, GraphQL, SQL `SELECT` |
| Consistency | Every write is atomic and durable before it's acknowledged; multi-document transactions are serializable for the documents they touch |
| Performance | Field, composite, unique and text indexes; an index advisor; an LRU memory cache; SSTables with Bloom filters; Zstandard compression |
| Change data | An ordered change feed with an on-disk history; streams (publish/subscribe) with consumer groups; plugins for Kafka, Kinesis, OpenTelemetry and more |
| Logic | Functions (saved queries, aggregations, transactions, scripts in Python, TypeScript or JavaScript), schedules, and triggers that run code before or after writes |
| Distribution | Several servers form a lattice with automatic discovery, election, replication and failover, built to stay up on slow and shared CPUs. Slicing spreads the data across the replicas. Synchronous acknowledgements, a quorum, and write forwarding are optional. Each hex checks for new releases; HexDB Enterprise updates a lattice one hex at a time |
| Security | Sessions, API keys, TOTP MFA, built-in and custom roles with row filters, hidden and masked fields (PCI DSS-style card-number masking) and folder limits for files, an audit trail, AES-256-GCM encryption at rest, TLS, authenticated hex-to-hex traffic |

What it doesn't do (yet):

- Insert or update through SQL. SQL reads, and deletes by condition (`DELETE ... WHERE`); other writes go through REST, GraphQL, gRPC and the drivers.

## 2. Terminology

**Hex.** One running HexDB server.

**Vertex.** One of the six regions of a hex's memory. Every document held in memory is split into six fragments with Reed-Solomon coding (four data, two parity), one fragment per vertex. Any two vertices can be lost or corrupted and the document is still rebuilt. See [Memory and vertices](#memory-and-vertices).

**Tessellation.** A collection of documents, like a table or a MongoDB collection. Roles are granted per tessellation. Names are 1-64 letters, digits, `_` or `-`, unique ignoring case. They can't start with `_` (reserved for system tessellations) or match an API route name (`users`, `roles`, `streams`, `functions`, `settings`, ...).

**Files tessellation.** A tessellation of kind `files`: each document describes a stored file, whose content is in the chunk store. See [Files](#16-files).

**Chunk.** A piece of a file's content (about 2 MB), stored once however many files contain it, and split into six fragments across the vertices.

**Document.** A JSON object with an `id`. HexDB generates IDs as ULIDs: 26-character strings that sort by creation time.

**Lattice.** A group of hexes with the same `network.lattice_name` and lattice secret that can reach each other. A single hex is a lattice of one.

**Hex roles:**

| Role | What it does |
| --- | --- |
| Overseer | The one hex that takes writes. It publishes the change feed and runs plugins, stream sources and destinations, and schedules |
| Harvester | A read replica that follows the Overseer and can be elected Overseer if it fails |
| Replicant | A standby copy that follows the Overseer but is never elected; for backups and rebuilding Harvesters |
| Oracle | The lattice's AI hex: it answers the AI questions (MCP, the chat, A2A), keeps no user data and is never elected. See [The Oracle](#the-oracle) |

**System tessellation.** A tessellation HexDB manages itself, such as `users`, `roles`, `_audit`, `_streams` or `_functions`. The generic document routes refuse them. They're stored, encrypted and replicated like user data.

## 3. Running HexDB

### Configuration files

A hex reads its configuration from:

1. `hexdb.toml`, found through `--config <path>`, then the `HEXDB_CONFIG` variable, then `./hexdb.toml`, then `hexdb.toml` next to the executable, then `hexdb.toml` in the user's HexDB folder (`%LOCALAPPDATA%\HexDB` on Windows, `~/Library/Application Support/HexDB` on macOS, `$XDG_CONFIG_HOME/hexdb` or `~/.config/hexdb` elsewhere; `HEXDB_HOME` overrides it). Without one, built-in defaults apply.
2. `hexdb.local.toml` next to it, if present. Values here override `hexdb.toml`. This is where secrets go; the repository ignores the file.
3. Environment variables named `HEXDB_<SECTION>__<FIELD>` (two underscores), for example `HEXDB_NETWORK__API_ENDPOINT=0.0.0.0:7700`. List settings (`peers`, `trusted_proxies`, `previous_lattice_secrets`, `previous_encryption_keys`) take comma-separated values.
4. Runtime settings saved from the admin UI (`settings.hxe` in the data directory). These apply on top of everything else; see [Runtime settings](#runtime-settings).

Relative paths in the file (`storage.path`, `ui.path`, `plugins.registry`) resolve against the config file's folder.

The one required setting is `storage.encryption_key`: 32 random bytes, base64-encoded, with a `base64:` prefix. Generate one with `hexdb secret` or `echo "base64:$(openssl rand -base64 32)"`. Without the key, the data can't be read. Back it up separately from the data. (Or keep it only wrapped by AWS KMS or Azure Key Vault: see [Customer-managed keys](#customer-managed-keys).)

`hexdb init` writes a starting configuration: `hexdb.toml` (data in `./data` beside it, and the admin UI that shipped with this copy of HexDB) and `hexdb.local.toml` with a new key, readable by the user only. It writes to the user's HexDB folder, or to `--dir <folder>`, and never replaces a file that exists. `hexdb start` runs it by itself when it finds no configuration and no key in the environment, which is what happens on the first start after installing HexDB.

```toml
# hexdb.local.toml
[storage]
encryption_key = "base64:..."

[network]
lattice_secret = "base64:..."   # optional; see section 19
```

### Starting and stopping

```bash
hexdb init             # create a configuration with a new key (hexdb start does this when there's none)
hexdb start            # in the foreground
hexdb start -s         # in the background, restarted if it crashes; output goes to hexdb.log in the data directory
hexdb stop             # graceful: drains the WAL and flushes to SSTables
hexdb stop --force     # kill a server that won't stop (unflushed writes come back from the WAL)
hexdb health
HEXDB_TOKEN=hxk_... hexdb status
HEXDB_TOKEN=hxk_... hexdb backup        # a consistent backup while running; --list shows them
HEXDB_TOKEN=hxk_... hexdb sql "SELECT COUNT(*) FROM orders"   # see section 10; -p fills ? parameters, --json prints the raw answer
HEXDB_TOKEN=hxk_... hexdb doc insert orders '{"total": 42}'   # documents, transactions, schemas: see section 5's Command line
HEXDB_TOKEN=hxk_... hexdb rm orders --filter '{"status": "cancelled"}'   # shows what would go, then asks; see below
HEXDB_TOKEN=hxk_... hexdb deletes list                     # the delete history; show, restore and purge <batch>
HEXDB_TOKEN=hxk_... hexdb trash orders                     # what's in a tessellation's trash
```

`hexdb rm <tessellation>` deletes documents by ID (`hexdb rm orders 01J... 01J...`), by `--filter`, a folder of a files tessellation (`/path`, with `-r` for everything below it), or with `--all` everything. It always asks the server first what would go (the matches and what cascades from them), shows it, and asks: you type the tessellation's name for `--all`, the root folder or more than 100 documents, and answer y otherwise. A plain delete by ID with nothing cascading doesn't ask. Without a terminal it needs `--yes`. The delete carries the previewed count as `expect`, so it fails instead of deleting more if the data changed in between, and prints the batch with the command that undoes it (`hexdb deletes restore <batch>`).

`hexdb start` runs the `hexdb_api` binary found next to the CLI (or on `PATH`, or `--server-bin`). The server writes `hexdb.pid` to its data directory: its PID, endpoint, executable, start time and a one-time shutdown token. The file is readable by its owner only. `hexdb stop` posts the token to `POST /shutdown`. `--force` kills the process only if its executable and start time match the file, so a stale file can't kill an unrelated process that reused the PID.

The CLI sends `--token` (or `HEXDB_TOKEN`) only over HTTPS or to this machine (`localhost`, `127.0.0.1`, `::1`): to another host over plain HTTP it refuses, since anyone on the network could read the token. Set `HEXDB_ALLOW_PLAINTEXT=1` for a network you trust.

### The first administrator

With no users, the first start creates the administrator named by `security.admin_login` (default `hexdbadmin`). If `security.admin_password` is empty (recommended), HexDB generates a password, prints it once on the console, and writes it to `initial-admin-password.txt` in the data directory, readable by the owner only. It's never written to the log. Delete the file once you've signed in.

**The first password works once.** Generated or configured, the first administrator's password is for one sign-in, which must choose a new password (`security.change_first_password`, default true). The sign-in page asks for it; over the API, `POST /auth/login` answers 403 `password_change_required` until the request also carries `"new_password"`, which then replaces the old one before a session starts. So a password that passed through a configuration file, a secret store, a console or a hosting dashboard stops working as soon as it's used, and only the administrator knows the one they go on with. Turn it off only for automation that signs in with the configured password again and again (test suites, demos).

**Other one-time passwords.** An administrator can give any user a temporary password: tick "Must choose a new password at the next sign-in" on the Users page (on by default for a new user), or send `"password_change_required": true` with `POST /users` or with a new `password` in `PATCH /users/<login>`. A new password without it is the user's own. `hexdb reset-password` sets it too (see below). The flag is about the password only: API keys the user already has keep working. A sign-in on a replica sends the new password's hash to the Overseer over the lattice's signed connection (`/lattice/first-password`), which stores it only if the password still needs changing and hasn't changed meanwhile. A user with MFA gives their code in the same request as the new password; the new password is asked for first, so the code isn't used up by a sign-in that can't finish. Each change is audited as `auth.password_change` with `{"required": true}`.

### A forgotten password

An administrator resets another user's password, unlocks the account or turns off its MFA on the Users page. When the administrator's own password is lost, reset it from the server's machine:

```bash
hexdb reset-password                    # the user named by security.admin_login
hexdb reset-password --login alice      # another user (login or user ID)
hexdb reset-password --mfa-off          # also turn off MFA (lost authenticator and backup codes)
hexdb --config /etc/hexdb/hexdb.toml reset-password   # the server's configuration, if it isn't found by default
```

Only someone who can write to the server's storage folder (`storage.path`) can reset a password this way. That folder already holds the data and is readable only by the server's account, so the reset grants nothing new, and no network request can start one. Run the CLI as the server's account or as an administrator of the machine. In Docker, run `docker exec -u hexdb <container> hexdb reset-password`; the image's `HEXDB_CONFIG` points the CLI at the server's configuration. In a lattice, run it on the Overseer's machine (users are written there).

**What the reset does.** The user gets the new password, for one sign-in that chooses their own (see [The first administrator](#the-first-administrator)); the account is unlocked; its failed sign-ins are cleared (on this hex and lattice-wide); every session it had is signed out; with `--mfa-off`, its authenticator, pending enrollment and backup codes are removed. Roles aren't changed. The server logs a warning and records `user.password_recovered` in the audit trail (actor `-`, client `local`, details `{"mfa_turned_off": true|false}`).

**What the CLI does.**

1. It generates a password: 18 random bytes from the operating system, URL-safe Base64 (24 characters).
2. It deletes any earlier answer (`reset-password.result`), then writes `reset-password.request` into the storage folder. The request holds only the password's Argon2 hash; the password itself is never written anywhere.
3. If the server is running (or its runtime file can't be read, as for a Windows service), it waits up to 20 seconds for `reset-password.result`, prints the outcome and deletes the answer:

   ```text
   The password was reset and the user's sessions signed out.
     login:    admin
     password: 3kQ9...Vw
   Sign in and change it.
   ```

   A refusal (an unknown login, a hex that isn't the Overseer) is printed as `The server refused the reset: <reason>` and exits with status 1.
4. If the server isn't running, or doesn't answer within 20 seconds, the CLI leaves the request in place, prints the password and says it takes effect when the server takes the request (at its next start, or once a starting hex has finished its election). It exits with status 0.

**The files.** Another program on the server's machine can reset a password the same way, without the CLI, by following this protocol. Both files are plain JSON in the storage folder, created with the folder's own permissions (they hold no secret, so the CLI and a server running under another account can each read what the other wrote).

`<storage.path>/reset-password.request`, written by the requester:

```json
{ "login": "admin", "password_hash": "$argon2id$v=19$m=19456,t=2,p=1$<salt>$<hash>", "turn_off_mfa": false }
```

- `login`: the user's login (case doesn't matter) or user ID. Surrounding spaces are ignored.
- `password_hash`: an Argon2 hash of the new password in PHC string format (`$argon2id$...`, `$argon2i$...` or `$argon2d$...`). Any parameters work: sign-in reads them from the string. HexDB itself uses Argon2id with m=19456, t=2, p=1.
- `turn_off_mfa` (optional, default false).

`<storage.path>/reset-password.result`, written by the server:

```json
{ "login": "admin" }
{ "login": "nobody", "error": "User 'nobody' not found." }
```

- On success, `login` is the user's login as stored, and there's no `error`.
- On failure, `error` says why. The reasons are an unreadable request (`login` is then empty), a `password_hash` that isn't an Argon2 hash, an unknown user, or a hex that isn't the Overseer (the message names the Overseer's address). Nothing is changed on failure.
- The server never deletes the answer. The requester reads it and deletes it. Delete any old answer before writing a new request, so the next answer is the one for that request.

**How the server handles a request.**

- It looks for the request at startup and then every 2 seconds.
- A hex that isn't the Overseer and doesn't yet know which hex is (one still in its first election) leaves the request where it is and takes it later.
- Otherwise it deletes the request first, so a request is applied at most once, then applies it and writes the answer. A request the server can't delete isn't applied: it logs a warning instead.
- A replica that knows the Overseer consumes the request and answers with an error naming it. Write the request on the Overseer's machine.

**Checklist for another program.** Write the request atomically (to a temporary name in the same folder, then rename it), so the server never reads half a file. Then poll for the answer for up to about 20 seconds, read it, and delete it. HexDB never sees the password, so it can't apply its password policy: generate a long random one, or check at least 12 characters, not containing the login. Show or deliver the password only after the answer reports success.

For example, in Python with the `argon2-cffi` package:

```python
import json, os, secrets, time
from argon2 import PasswordHasher

storage = "/var/lib/hexdb"                       # the server's storage.path
password = secrets.token_urlsafe(18)             # 24 characters, as the CLI makes
request = {"login": "admin", "password_hash": PasswordHasher().hash(password), "turn_off_mfa": False}

result = os.path.join(storage, "reset-password.result")
if os.path.exists(result):
    os.remove(result)                            # the next answer is this request's
tmp = os.path.join(storage, "reset-password.request.tmp")
with open(tmp, "w") as f:
    json.dump(request, f)
os.replace(tmp, os.path.join(storage, "reset-password.request"))

for _ in range(80):                              # up to 20 seconds
    if os.path.exists(result):
        with open(result) as f:
            answer = json.load(f)
        os.remove(result)
        if "error" in answer:
            raise SystemExit("refused: " + answer["error"])
        print(answer["login"], password)
        break
    time.sleep(0.25)
else:
    print("no answer yet: the reset applies when the server takes the request")
```

### Docker

The [Dockerfile](Dockerfile) builds an image with the server, the CLI, the admin UI, and Python and Node.js for script functions. HexDB runs as the unprivileged user `hexdb`: the entrypoint starts as root only to give the data volume to `hexdb` (some platforms, Fly.io among them, create volumes owned by root), then drops to it. Started with `--user`, it runs as that user. On Fly.io it sets `network.advertise_host` to the machine's private address (`<machine>.vm.<app>.internal`) unless you set it. Configuration lives in `/etc/hexdb/hexdb.toml` ([docker/hexdb.toml](docker/hexdb.toml)) and data in the volume `/var/lib/hexdb`.

```bash
docker run -p 7700:7700 -v hexdb-data:/var/lib/hexdb \
  -e HEXDB_STORAGE__ENCRYPTION_KEY="base64:..." hexdb
```

Since 2.7.2 the images are built on Wolfi (Chainguard's open-source distribution for containers), whose packages are rebuilt as soon as upstream fixes land, so they carry far fewer known vulnerabilities than a Debian base: the 2.7.2 images scanned clean with Trivy when they were built. Each release's scans are attached to it (see [packaging/trivy-triage.md](packaging/trivy-triage.md)).

Since 2.5.9 each release also has a slim image, `ghcr.io/dreaminhex/hexdb:<version>-slim` (`docker build --target slim .`): the server, the CLI and the admin UI only, without Python, Node.js, Tesseract, ffmpeg or curl. Script functions are turned off in it (`functions.scripts = false`), and OCR and the thumbnails only ffmpeg makes aren't available; everything else is the same. It's less than half the size and has far fewer operating-system packages to patch (see [packaging/trivy-triage.md](packaging/trivy-triage.md)). Use it unless you need those features.

The server writes only its volume, so it also runs with a read-only root file system, no Linux capabilities and no privilege escalation; the parser sandbox (with its seccomp filter) works under Docker's default seccomp profile:

```bash
docker run --read-only --tmpfs /tmp --cap-drop ALL --security-opt no-new-privileges \
  -p 7700:7700 -v hexdb-data:/var/lib/hexdb -e HEXDB_STORAGE__ENCRYPTION_KEY="base64:..." hexdb
```

[docker-compose.yml](docker-compose.yml) runs a three-hex lattice (two Harvester candidates and a Replicant) on ports 7700, 7710 and 7720, with those settings.

### On Kubernetes

The Helm chart ([deploy/helm/hexdb](deploy/helm/hexdb)) runs a single hex or a lattice as a StatefulSet. It's published with every release as an OCI chart:

```bash
helm install hexdb oci://ghcr.io/dreaminhex/charts/hexdb                  # one hex
helm install hexdb oci://ghcr.io/dreaminhex/charts/hexdb --set replicas=3 \
  --set persistence.size=100Gi --set ramMb=4096                             # a lattice of three
kubectl port-forward svc/hexdb 7700:7700                                    # then http://localhost:7700/ui/
kubectl get secret hexdb -o jsonpath='{.data.admin-password}' | base64 -d     # the first administrator's password
```

- **Hexes.** Each pod is a hex with its own volume (`persistence.size`, the cluster's default storage class unless `persistence.storageClass` is set). They find each other through a headless Service that lists pods before they're ready, so the lattice forms while they start, and each announces its own DNS name (`hexdb-0.hexdb-hexes.<namespace>.svc.cluster.local`). The `hexdb` Service sends requests to any hex; replicas answer reads and forward writes to the Overseer. Use an odd number of replicas, 3 or more, for failover.
- **Secrets.** On first install the chart creates a Secret with a new storage encryption key and lattice secret, keeps them on upgrades, and leaves the Secret in place if the release is deleted (`helm.sh/resource-policy: keep`), so the volumes stay readable. Back the key up (the install notes show how). It also holds the first administrator's password (`admin-password`): `admin.password` if set, otherwise generated there, so it never appears in a log. To bring your own, create a Secret with `encryption-key` and `lattice-secret` (each `base64:<32 bytes>`, from `hexdb secret`) and `admin-password`, and set `existingSecret`; without `admin-password`, HexDB generates the password and prints it once in the first hex's log. Every hex of the release shares the key.
- **Settings.** `latticeName`, `admin.login`, `admin.email` and `admin.password` (empty: generated into the Secret), `ramMb` (memory before flushing; also ranks hexes in elections), `diskMb` (default 90% of the volume), `resources`, `service`, `ingress`, and `extraEnv` for any other `HEXDB_<SECTION>__<FIELD>` setting. Lattice-wide settings (AI, CORS, A2A, ...) are set once, in the admin UI or with `hexdb config`.
- **Malware scanning.** The chart can run one ClamAV for the release (`clamav.enabled`, off by default; without it, uploads are scanned by YARA-X alone; `clamav.image`, `clamav.resources`, 3-4 GB of memory) with [deploy/clamav/clamd.conf](deploy/clamav/clamd.conf)'s limits, and points every hex at it, so uploads are scanned by ClamAV and YARA-X (see [Malware scanning](#malware-scanning)). Its pods are labelled apart from the hexes'. Until its signatures load, uploads are held. Its image, `ghcr.io/dreaminhex/hexdb-clamav`, is the official one with Alpine's current packages (see [Setting up ClamAV](#malware-scanning)); each chart pins the one its release scanned. It is published for amd64 only, so the scanner is scheduled on amd64 nodes (`clamav.nodeSelector`, `kubernetes.io/arch: amd64`); an arm64-only cluster needs a scanner image built for arm64 in `clamav.image` and a matching `clamav.nodeSelector`.
- **Hardening.** Pods run as the image's unprivileged user (10001) with a read-only root file system, no Linux capabilities, no privilege escalation and the runtime's default seccomp profile; `/tmp` is an emptyDir.
- **Probes.** Readiness uses `GET /ready`, so a pod gets traffic only once it has the data; liveness uses `GET /health`.
- **A forgotten admin password:** `kubectl exec hexdb-0 -- hexdb reset-password`, on the Overseer's pod (see [A forgotten password](#a-forgotten-password)).

### As a service

[packaging/systemd/hexdb.service](packaging/systemd/hexdb.service) runs HexDB under systemd. The Debian package (from the APT repository, or built by `cargo deb -p hexdb_api`) installs it, creates a `hexdb` user and a key in `/etc/hexdb/hexdb.local.toml`; start it with `sudo systemctl enable --now hexdb`. Homebrew runs it with `brew services start hexdb`. On Windows, run it as a service from an elevated (administrator) prompt:

```powershell
hexdb --config C:\HexDB\hexdb.toml service install   # starts with Windows; --name, --account, --server-bin
hexdb service start
hexdb service status
hexdb service stop                                    # graceful: flushes to disk first
hexdb service uninstall                               # data and configuration stay
```

The service runs `hexdb_api --service --config <hexdb.toml>` under its own virtual account, `NT SERVICE\HexDB`, not LocalSystem. Install gives that account read access to the configuration file and its `hexdb.local.toml` (only those files, not their folder) and modify access to the data directory (all are private to their owner otherwise); with `--account` you grant access yourself. Its recovery actions restart it 5, 10 and 30 seconds after a crash (or any nonzero exit), resetting after a day. Output goes to `hexdb.log` in the data directory. The CLI's `hexdb stop` can't stop the service (the runtime file is private to the service's account); use `hexdb service stop`. Without a service, `hexdb start -s` runs it in the background, restarted if it crashes, until you sign out. Every way to install HexDB is listed in the README's Installing section, and [packaging/RELEASING.md](packaging/RELEASING.md) explains how each is built.

### On a Raspberry Pi

A Raspberry Pi 3, 4, 5 or Zero 2 W running a 64-bit OS (64-bit Raspberry Pi OS, Ubuntu, Debian) is an ordinary Linux arm64 machine: use the Linux arm64 release archive, the arm64 Debian package or the `linux/arm64` Docker image. CI runs the whole test suite on 64-bit ARM.

On a 32-bit OS (ARMv7), build from source with `cargo build --release --target armv7-unknown-linux-gnueabihf`; there are no 32-bit release builds. It works the same, except that the parser sandbox has its resource limits but no seccomp filter (no 32-bit ARM support in the filter library; `/status` shows `storage.files.parser_sandbox.seccomp: false`).

The defaults assume a few GB of memory. On a board with 1 or 2 GB:

```toml
[memory]
ram_mb = 256              # documents held in memory (default 1024)

[files]
cache_mb = 16             # recently read file content (default 64)
sandbox_memory_mb = 256   # per file being parsed (default 1024); larger images may then get no thumbnail
```

Keep the data directory on an SSD (USB 3) rather than the SD card: the write-ahead log and compaction write steadily, and SD cards are slow and wear out. Thumbnails and AI tagging are the heaviest background work; turn thumbnails off with `files.thumbnails = false` if uploads are slow. Hexes find each other through `network.peers` and by scanning ports on their own machine, not by broadcasting, so on a LAN of Pis list each one's discovery address (`<ip>:7702`) in the others' `network.peers`.

## 4. The admin UI

The admin UI is at `/ui/` on every hex (`/` redirects there). It's built from [hexdb_admin](hexdb_admin) into `hexdb_admin/dist`, which `ui.path` points at. Everything it does goes through the same API as any client, with the signed-in user's permissions. Pages and buttons a user can't use are hidden, and the server refuses them anyway.

The menu on the left has one entry for each job. An entry with several pages shows them as tabs at the top.

| Menu | Pages |
| --- | --- |
| Home | How the lattice is doing |
| Ask Tess | Questions about your data in plain words |
| Query | Run a query, Slow queries |
| Data | Tessellations, Documents, Schemas, Trash |
| Files | Browse files, Approvals, Shared links, Quarantine |
| Automation | Functions, Streams, Queues |
| People | Users, Roles, Sign-ins |
| Security | Audit trail, AI security reviews, Blocked addresses |
| Connections | Integrations, Plugins |
| Servers | Updates, Partitions, Logs |
| Settings | Every setting you can change without editing a file |

**Finding something.** The search box at the top of every page (Ctrl+K, Cmd+K on macOS) finds pages, single settings and your tessellations, by everyday words or by a setting's technical name: "clamav", "virus", "backup", `files.scanning`. Picking a setting opens it, marked.

### Settings

Settings are grouped by what they're for, each group with its state (such as "ClamAV is scanning" or "Not set up"):

| Group | What's there |
| --- | --- |
| Email | The mail server and sender, and a test email |
| Files and malware scanning | ClamAV's address and a test of it, scanning on or off, upload limits, file approvals |
| AI and Tess | The AI provider, key and model, what the AI may do, usage and estimates |
| Backups | The copy in cloud storage, and restore tests |
| Alerts and reports | Alert channels, AI security reviews, the daily digest |
| Signing in | Session length, lockouts, your company's sign-in provider |
| Shared links | Whether links are allowed, passwords and how long they last |
| Audit history | How long events are kept, and the write-once archive |
| Apps and connections | Websites that may call the API, other AI agents, plugins |
| Updates | How servers on Fly.io move to a new version |
| Memory, disk and limits | This server's memory, disk and request limits |
| Copies and failover | How servers keep copies of each other's data |
| Change history | Every change with a Roll back button, each server's applied version, and the effective configuration with secrets hidden |

- Most settings are shared by the whole lattice (see [Lattice configuration](#lattice-configuration)). Those marked "For this server only" belong to the hex you're signed in to (see [Runtime settings](#runtime-settings)).
- Settings few people change are folded under Advanced. "Show technical names" shows each setting's name for `hexdb config` and the API.
- Changes wait in a bar at the bottom until you press Save. A setting that needs a restart says so until the server has restarted.
- Secrets are write-only: the page shows whether one is set, never its value.
- The former Configuration page is part of Settings; `/ui/configuration` opens it.

### Pages

**Home** (needs `status`)
- Cards: documents, tessellations, memory and disk against their budgets, operation rates, uptime.
- An activity chart: documents per tessellation, operations per minute, or storage, over 15 minutes to 6 hours.
- Vertex health: a hexagon of the six fragments.
- The lattice card: each hex's role, version, address, replication state and lag, with an arrow on hexes that need an update. Administrators get "Add a hex", which shows the settings a new server needs to join; see [Adding a hex](#adding-a-hex).
- A banner when a newer release is out or the hexes run different versions, naming the hexes behind and linking the release notes; on HexDB Enterprise it has the button for a rolling update, and shows its progress hex by hex (see [Operations](#23-operations)).
- A per-tessellation table. On a replica, a banner names the Overseer. For users with the `maintenance` permission, "Flush to disk" writes unflushed data to SSTables and "Back up" writes a backup (see [Operations](#23-operations)).

**Run a query.** A console for GraphQL and SQL, switched at the top left. GraphQL has schema-aware completion and validation, and variables; SQL has table and column completion, `?` or `$1` parameters (a JSON array), and runs `SELECT`s and `DELETE ... WHERE` (see [SQL](#10-sql); a delete is restorable from the Trash page, and deleting a whole table needs the API's `all`). Both have examples written against the tessellations the hex has, history, and JSON or table results. Ctrl+Enter (Cmd+Enter on macOS) runs the query.

**Slow queries.** The query shapes that cost the most on this hex, and those that need an index (see [The query advisor](#the-query-advisor)).

**Tessellations**
- Create and delete tessellations and see their sizes.
- The key button opens the indexes dialog. It lists indexes, creates field or text indexes (choosing an analyzer for text), and has a Suggestions section. "From recent queries" runs the rule-based advisor; "Ask Tess" adds the configured AI provider's suggestions. Each suggestion has a button to apply it.
- The document button opens the schema dialog. It shows the version history and any migration in progress, and edits the next version. Check reports compatibility and how many existing documents wouldn't fit (running migration functions on them); Save registers the version. "Roll back to" restores an earlier version's fields.

**Documents.** Pick a tessellation, filter with JSON, sort and page. Files tessellations are listed too: each file is a document whose `meta` holds its extracted metadata, so `{"meta.artist": "Ashes Gone"}` filters files (files are added on the Browse files page, not here). A side panel creates, edits (with an optional TTL) and deletes documents. Delete matching (Delete all, without a filter) shows what the applied filter would delete, the cascade included, and asks for the tessellation's name to delete everything or more than 100 documents. After a delete, Undo restores it. The footer shows which index answered the query.

**Schemas.** Every tessellation with its schema version, and a mark on those with a version waiting to be applied. Pick one to see its version history, migration progress and rollback, and to edit the next version in a JSON editor that marks errors as you type and completes schema keywords. A tessellation's parent links, and the tessellations that link to it, are listed above the versions. The editor starts from the current version, or on a tessellation without a schema, from one read from its documents (see [Schemas](#13-schemas)). Check reports compatibility and how many existing documents would fit; saving checks first, refuses an incompatible version, and asks before saving one some documents wouldn't fit. **Save, apply later** keeps the version without applying it (writes follow the current version until then); **Save and apply now** registers it and migrates existing documents in the background. A saved version can be applied, edited or discarded. The same editor is in the schema dialog on the Tessellations page.

**Trash.** The delete history: each delete with its kind, who made it, what it removed and whether it's in the trash, restored or purged, with details, Restore and Purge (see [The trash and the delete history](#the-trash-and-the-delete-history)). Users with `audit` see everyone's deletes.

**Browse files.** Browse a files tessellation by folder, as a grid with thumbnails or as a list, or pick a type (audio, images, video, documents, archives) to list those files from every folder below. Upload by dropping files or with the Upload button (large files resume after a dropped connection), and search names, tags and metadata. Audio files have a play button in the grid and the list; they play in a bar at the bottom of the page (one at a time, streamed with Range requests, so long WAV masters start at once and can be seeked). When a search finds nothing, the page looks for close matches instead, so a typo such as "tatoo" still finds "tattooed". Videos without a server thumbnail show a frame the browser decodes itself. Open a file to preview it (images, audio, video), read its metadata, edit its name, folder, tags and description, download or restore earlier versions, or move it to the trash. Delete folder deletes a folder and everything below it, after showing what would go. The Trash view restores or deletes trashed files.

**Approvals.** Uploads held for approval (see [File approvals](#file-approvals)): those waiting for your decision, the pending ones, or all you take part in. A submission opens in a side panel with a preview and a download, its reviewers and their decisions, Approve and Decline with a note, its threads with replies and Resolve, and Withdraw, Change reviewers and Roll back for those allowed. The bell in the page header and the Files link show how many are waiting: for administrators, every pending upload; for everyone else, those waiting for their decision. The bell lists them, and picking one opens it here. On the Browse files page, a tessellation with approvals on says so above its files, with the pending count and a link to this queue. Administrators set the rules under Settings, Files and malware scanning.

**Quarantine** (administrators). Uploads the malware scan stopped, with what matched, and Rescan now (see [Malware scanning](#malware-scanning)).

**Functions**
- Functions: create and edit with a template for each kind, run with parameters, see the result and timing.
- Schedules (administrators): interval or cron, last and next run, last status, run now.
- Triggers (administrators): the tessellation, events and timing of each trigger, its runs, failures and refusals, and create, edit, disable and delete.

**Streams**
- Lists the streams you can read. Administrators and stream managers create and edit them: retention, sources and destinations as JSON.
- A stream's panel shows delivery status for each source and destination, consumer groups with their pending counts, a publish box, and the messages.

**Users.** Create, edit, lock, reset passwords, reset MFA, grant roles with the tessellations (or `stream:<name>`) they apply to, and set attributes that role filters refer to.

**Roles.** The built-in roles and who holds them. Create, edit and delete custom roles by picking permissions and, optionally, restrictions (row filters and hidden fields) as JSON.

**Sign-ins** (administrators). Who signed in and from where, on a map and in a table.

**Audit trail** (needs `audit`). Security events, newest first, filtered by user, action area, target, outcome and time.

**Plugins** (needs `plugins`). Each plugin's type, runtime, state, deliveries, restarts and last error.

**Logs** (needs `logs`). The server's recent log, tailed live, with level, module and text filters.

**Your account** (your name, at the bottom of the menu). Change your password, set up or turn off MFA, regenerate backup codes, and create or revoke API keys.

The header's sun/moon button switches between light, dark and system themes.

## 5. Documents

Documents are JSON objects. Responses add `id`, `_expires_at` when a TTL is set, and `_schema` when the tessellation has a schema. All three are ignored if sent in a body. A write to a tessellation that doesn't exist creates it.

### Writing safely: the short version

Every write in HexDB is atomic and durable before it's acknowledged. On top of that:

| Write | All or nothing | Safe to retry | Guards |
| --- | --- | --- | --- |
| Insert (`POST /{t}`, `/_bulk`) | Yes, a bulk insert too | `Idempotency-Key` | Schema; [enforced parent links](#enforced-links) refuse a parent that doesn't exist |
| Replace, patch (`PUT`, `PATCH /{t}/{id}`, `/_bulk`) | Yes | `Idempotency-Key` | In a [transaction](#11-transactions): `if_version` (optimistic locking) or `if_match` (a filter the document must match) |
| Upsert by key fields (`/_upsert`) | Yes | `Idempotency-Key` | One upsert at a time per hex, so two can't both insert the same key; a unique index makes it hold for every write |
| Update by filter (`/_update`) | Yes | `Idempotency-Key` | Refused without a filter unless `"all": true`; at most 100,000 documents |
| Delete (`DELETE /{t}/{id}`, `/_delete`, folders) | Yes, cascade included | `Idempotency-Key` | Refused without a filter unless `"all": true`; `dry_run` previews and `expect` caps the count; `restrict` links refuse; everything goes to the trash, restorable as one batch |
| Transaction (`/transactions`) | Yes, up to 1,000 operations | `Idempotency-Key` | Serializable for the documents it touches; `if_version`, `if_match`, `check` |

- **Idempotency.** A write sent with an `Idempotency-Key` stores its result with the write itself, in one atomic log record. Sending it again with the same key (after a timeout, a dropped connection or a crash) returns that first result with `Idempotent-Replayed: true` and writes nothing. See [Idempotency keys](#idempotency-keys). The drivers retry a write that carries a key (on 429 and 503), and every write `hexdb doc`, `hexdb tx` and `hexdb rm` send carries one.
- **Concurrency.** Writes that read first (replace, patch, update, delete, transactions) check at commit that nothing they read has changed since; if it has, they're planned again. A replica forwards writes to the Overseer, which runs them all.
- **Ownership.** A [parent link](#parent-links-and-cascading-deletes) in a schema says which document owns another. Deleting the owner cascades, is refused, or unlinks, as the link says. With `"enforce": true` the link works like a foreign key: no document can name a parent that doesn't exist, whatever the timing.
- **Undo.** Every delete goes to the trash, and the delete history can put back everything one request deleted in one step. See [The trash and the delete history](#the-trash-and-the-delete-history).

### Errors

Errors have one shape:

```json
{ "error": { "code": "not_found", "message": "Document 01J... not found in 'articles'." } }
```

| Status | Code | Meaning |
| --- | --- | --- |
| 400 | `invalid_request` | Malformed JSON, bad parameters or invalid values |
| 400 | `filter_required` | A delete or update by filter without a filter and without `"all": true` |
| 401 | `unauthorized` | Missing, expired, revoked or invalid credentials |
| 401 | `mfa_required` | Sign-in needs an MFA code (or the code was wrong) |
| 403 | `password_change_required` | The password works once: send `new_password` with it to finish signing in |
| 403 | `forbidden` | Your roles don't allow it, or a system tessellation via document routes |
| 403 | `cross_origin` | A cookie-authenticated change from another site (CSRF protection) |
| 403 | `blocked` | The client's address is on the [IP blocklist](#ip-blocklist) |
| 404 | `not_found` | Unknown document, tessellation, user, role, stream or function |
| 409 | `conflict` | Already exists, a failed precondition or unique index, or an idempotent request in progress |
| 409 | `count_changed` | A delete would remove a different number of documents than its `expect` |
| 409 | `has_children` | Documents link to what's being deleted with `on_delete: restrict` |
| 410 | `history_expired` | A change feed position older than the kept history |
| 413 | `document_too_large` | A document over `limits.max_document_kb` |
| 413 | `too_large` | A request body over its limit |
| 413 | `too_many` | A delete would remove more than 100,000 documents and files |
| 421 | `read_only_replica` | A write sent to a replica with forwarding off |
| 422 | `idempotency_key_reused` | An `Idempotency-Key` reused with a different request |
| 422 | `schema_violation` | A document that doesn't fit the tessellation's schema |
| 422 | `parent_missing` | A document names a parent that doesn't exist, through an [enforced parent link](#enforced-links) |
| 422 | `trigger_rejected` | A before trigger refused the write, or failed |
| 429 | `rate_limited` | Too many failed sign-ins (see `Retry-After`), this month's AI token budget is used up, or the AI provider is rate limiting |
| 502 | `overseer_unreachable` | A replica couldn't forward a write to the Overseer |
| 502 | `ai_provider_error` | The AI provider returned an error (its message, without the key) |
| 503 | `replication_timeout` | Committed, but fewer than `replication.min_acks` replicas confirmed in time |
| 503 | `no_quorum` | The Overseer can't see `replication.quorum` hexes, so it refuses writes |
| 503 | `stepping_down` | The Overseer was handing its role over and wrote nothing. Normally never seen: the request goes on to the next Overseer by itself. With `replication.forward_writes` off, or for an upload, send it again |
| 507 | `quota_exceeded` | An upload would take its user past their quota, or the files tessellation past its own (which applies to everyone, administrators included) |
| 401 | `password_required` | A sharing link has a password and none was given |
| 403 | `wrong_password` | A sharing link's password was wrong (counts toward the sign-in lockout) |
| 409 | `update_refused` | A rolling update can't start: one is already running, a hex isn't answering, every hex already runs the release, or a hex doesn't report its machine; the message says which |
| 416 | `range_not_satisfiable` | A download's `Range` starts past the end of the file |
| 421 | `sliced_replica` | A sliced replica doesn't serve WebSocket feeds; the message names the Overseer to connect to |
| 421 | `partition_epoch` | Between hexes only: the request was routed by another partition map, and was refused before it ran |
| 503 | `slice_moving` | Partitioning: the write's slice is fenced for a move for a few seconds; nothing was written. One document's writes and keyed writes are held and sent again for you first |
| 503 | `partition_unavailable` | Partitioning: the write belongs to a partition with no reachable Overseer, or not to this hex's; nothing was written |
| 422 | `file_quarantined` | The upload was flagged by malware scanning and kept in quarantine, not stored |
| 429 | `chat_limit` | The AI chat's per-user or per-address allowance is used up; the message says when it resets |
| 502 | `oracle_unreachable` | The Oracle couldn't be reached to answer an AI request |
| 503 | `rebuilding` | A new Overseer is still collecting the slices it lacks; retry after `Retry-After` |
| 503 | `scanner_unavailable` | ClamAV is configured but not answering, so uploads are held; retry after `Retry-After` |
| 503 | `content_unavailable` | A file's content can't be read here or fetched from another hex right now |
| 507 | `disk_full` | The data directory is over `storage.disk_mb`; deletes still work |

### Single documents

```bash
# Insert: 201 with the document and a Location header. ?ttl=<seconds> sets an expiry.
curl -X POST http://localhost:7700/articles -H "Content-Type: application/json" \
  -d '{ "title": "Quantum Tessellation", "tags": ["hexdb", "rust"], "published": true, "views": 445 }'

curl http://localhost:7700/articles/01JTY87RVJ9B5863KMB2YD896B             # the ETag header holds its version
curl -X PUT   http://localhost:7700/articles/01JTY... -H "Content-Type: application/json" -d '{ "title": "New" }'
curl -X PATCH http://localhost:7700/articles/01JTY... -H "Content-Type: application/json" -d '{ "views": 446, "tags": null }'
curl -X DELETE http://localhost:7700/articles/01JTY...                      # 204; the delete batch in X-HexDB-Delete-Batch
```

PUT replaces the whole document. PATCH is a JSON merge patch at the top level: fields are set, and a `null` field is removed. PUT and PATCH also accept `?ttl=`. A deleted document goes to the trash; see [Deleting](#deleting).

### Bulk writes, updates and upserts

Each of these is one atomic write: every document is written, or none is. Up to 10,000 documents and `limits.max_request_mb` (32 MB) per request.

```bash
# Insert many: a JSON array, or {"documents": [...]}
curl -X POST http://localhost:7700/articles/_bulk -H "Content-Type: application/json" -d '[{ "title": "One" }, { "title": "Two" }]'

# Replace (PUT) or patch (PATCH) many by id. A missing id fails the whole request with 404.
curl -X PATCH http://localhost:7700/articles/_bulk -H "Content-Type: application/json" \
  -d '[{ "id": "01J...", "published": true }, { "id": "01J...", "published": true }]'

# Patch every document matching a filter. Without a filter (or with {}) it needs "all": true.
curl -X POST http://localhost:7700/articles/_update -H "Content-Type: application/json" \
  -d '{ "filter": { "status": "draft" }, "update": { "status": "published" } }'
# => { "matched": 10, "modified": 10 }

# Insert or replace by key fields: a document whose key fields equal an existing one's replaces it
curl -X POST http://localhost:7700/customers/_upsert -H "Content-Type: application/json" \
  -d '{ "key": ["source_id"], "documents": [{ "source_id": 17, "name": "Ada" }] }'
# => { "inserted": 1, "replaced": 0, "ids": ["01J..."] }
```

Upserts on one hex run one at a time, so two concurrent upserts with the same key can't both insert. A unique index on the key fields adds a guarantee that holds for every kind of write.

### Idempotency keys

Every REST write accepts an `Idempotency-Key` header (1-255 printable ASCII characters). Every GraphQL document mutation accepts an `idempotencyKey` argument.

- The result is stored with the write, in the same atomic WAL record, for 24 hours.
- A retry with the same key and the same request returns the original response with `Idempotent-Replayed: true` instead of writing again, even after a crash.
- Reusing a key for a different request returns 422. A retry while the first request is still running returns 409.
- Keys are scoped to the user, so one user can't replay or block another's.
- A replay is answered under the caller's access as it is now, not as it was: a document the caller can no longer read is refused with 403, and hidden and masked fields follow the caller's current roles.
- With `replication.min_acks` set, a replay waits for the replicas like the original write, so a retry after a `replication_timeout` gets 503 again until enough replicas have the write.

Implementation: the record lives in the `_idempotency` system tessellation, keyed by user and key. It holds a hash of the method, path and body, plus the response. Writing it in the same batch as the data is what makes "written, but the response was lost" impossible to observe.

### TTLs

`?ttl=<seconds>` on POST, PUT or PATCH sets `_expires_at`. Expired documents read as not found immediately. A sweep (`memory.ttl_scan_frequency`) evicts them from memory, and compaction drops them from disk.

### Command line

`hexdb doc`, `hexdb tx`, `hexdb schema`, `hexdb rm`, `hexdb deletes` and `hexdb trash` do all of the above from a terminal or a script. They need `HEXDB_TOKEN` (or `--token`) and take `--url`. Data is JSON text, `@file.json`, or `-` for standard input.

```bash
export HEXDB_TOKEN=hxk_...

hexdb doc insert orders '{"customer": "ada", "total": 42}'
hexdb doc insert orders @orders.json                    # an array: one atomic write
hexdb doc get orders 01J...                             # the document, with its version as _version
hexdb doc patch orders 01J... '{"status": "paid"}' --if-version 812
hexdb doc replace orders 01J... @order.json
hexdb doc upsert customers --on source_id '{"source_id": 17, "name": "Ada"}'
hexdb doc update orders --filter '{"status": "draft"}' --set '{"status": "open"}'
hexdb tx @transfer.json                                 # {"operations": [...]}

hexdb schema show order_items                           # versions, parent links, children
hexdb schema check order_items @schema.json             # compatible? would the documents fit?
hexdb schema set order_items @schema.json

hexdb rm orders --filter '{"status": "cancelled"}'      # shows what would go, then asks
hexdb rm orders 01J... 01J...
hexdb rm media /2024/old -r
hexdb deletes list
hexdb deletes restore 01J...                            # undo a delete, cascade and all
hexdb trash orders
```

- **Every write is idempotent.** Each one carries an `Idempotency-Key`: `--idempotency-key <key>`, or a new one per command. If the connection drops, times out, or the hex answers 503 (an Overseer restarting or handing over), the CLI sends the write again with the same key, up to three times, so it's never applied twice. Running a command again with the same `--idempotency-key` prints the first result ("already done") and writes nothing.
- **Optimistic locking.** `--if-version` on `replace` and `patch` sends the write as a transaction with `if_version`: it fails with 409 if the document changed since you read it.
- **No accidental mass changes.** `hexdb doc update` and `hexdb rm` need a filter, IDs or a folder, or `--all`. Both say how many documents they'd change and ask: for everything, or more than 100 documents, you type the tessellation's name. Without a terminal they need `--yes`. `hexdb rm` sends the previewed count as `expect`, so it fails rather than delete more than it showed.
- `--json` prints the server's answer; `--ttl <seconds>` sets an expiry on `insert`, `replace`, `patch` and `update`.

### Deleting

Deleting is built to be hard to get wrong:
- **No filter, no delete.** A delete or update by filter without a filter (or with `{}`) is refused with 400 `filter_required` unless the request says `"all": true`.
- **One atomic batch.** Everything one request deletes (the documents it names or matches, what cascades from them through [parent links](#parent-links-and-cascading-deletes), and the files among them) is deleted in one commit, or not at all.
- **Nothing is gone at once.** Every delete moves the documents to the trash for `storage.trash_days` (30). Each request's delete is a *delete batch* that can be restored in one step or purged for good.
- **A record of it.** The delete history keeps who deleted what, when and how (`storage.delete_history_days`, 90). Deletes of more than one document go to the [audit trail](#the-audit-trail) too.

**Single documents.** `DELETE /{tessellation}/{id}` answers 204 with the batch in `X-HexDB-Delete-Batch`. If other documents link to it, they cascade, detach or block the delete as their links say.

**By filter.** `POST /{tessellation}/_delete` takes `filter`, `all`, `dry_run` and `expect`:

```bash
# Preview: what would go, the cascade included. Nothing is deleted.
curl -X POST http://localhost:7700/orders/_delete -H "Content-Type: application/json" \
  -d '{ "filter": { "status": "cancelled" }, "dry_run": true }'
# => { "dry_run": true, "matched": 12, "total": 40, "deleted": { "orders": 12, "order_items": 28 },
#      "detached": {}, "sample": ["orders/01J...", ...] }

# Delete exactly what the preview showed
curl -X POST http://localhost:7700/orders/_delete -H "Content-Type: application/json" \
  -d '{ "filter": { "status": "cancelled" }, "expect": 40 }'
# => { "batch": "01J...", "dry_run": false, "matched": 12, "total": 40, "deleted": { ... }, "detached": {} }

# Every document: say so
curl -X POST http://localhost:7700/scratch/_delete -H "Content-Type: application/json" -d '{ "all": true }'
```

- `expect` refuses with 409 `count_changed`, deleting nothing, unless exactly that many documents and files would go. It's checked again inside the commit, so a document added between the preview and the delete can't slip in. Clients that preview first should always send it; `hexdb rm` and the admin UI do.
- A dry run also lists `blocked`: children whose `restrict` link would refuse the delete.
- A role's row filter narrows the filter, as for `_update`: only documents the caller can see and change are matched.
- Deleting files by filter needs `delete` on the files tessellation; deleting documents needs `write`.
- GraphQL: `deleteDocuments(tessellation, filter, all, dryRun, expect, idempotencyKey)`. Transactions: a `delete_where` operation (see [Transactions](#11-transactions)).

**Limits.** One request deletes at most 100,000 documents and files, the cascade included; more is refused with 413 `too_many`, deleting nothing.

### Parent links and cascading deletes

A schema field can say which document owns this one:

```json
{ "fields": {
    "order_id": { "type": "string", "required": true, "parent": { "tessellation": "orders", "on_delete": "cascade" } }
} }
```

The field holds the parent's ID. When the parent is deleted, `on_delete` decides what happens to this document:

| `on_delete` | The child |
| --- | --- |
| `cascade` | Is deleted too, with its own children by their links |
| `restrict` | Refuses the parent's delete (409 `has_children`, naming the children) while it exists, unless the same request deletes it too |
| `detach` | Stays, with the link set to null; the field must be nullable or not required |

- `on_delete` has no default: what a delete does is always written down.
- A link marks ownership. HexDB stays a document store: there are no joins over links. Writes don't check that the parent exists unless the link is [enforced](#enforced-links).
- The parent can be any user or files tessellation, including the child's own (trees); a cycle ends when every document in it has been reached.
- Files tessellations can have parent links on a file's own fields (anything but the fields HexDB writes), so a file can belong to a document and go to the files trash with it.
- When a version with links is registered, HexDB checks the parent tessellation exists and gives each link field an index (unless an index already starts with that field), so finding the children is an index lookup. The index stays if the link is removed later; drop it yourself if you don't need it.
- A tessellation others link to can't be dropped (409, naming the links); remove the links first.
- `GET /tessellations/{name}` lists its `links` and the `children` that link to it.
- A cascade needs the right to change every document it reaches (`write`, or `delete` for files, within the role's row filters). If one is out of reach, the whole delete is refused with 403: never part of it.
- Cascaded deletes run before triggers, and appear in the change feed, like any other delete.
- A delete never leaves behind a child written while it ran: under the commit lock it looks the parent's children up again in the link's index, and if one appeared since its cascade was planned, it plans again and takes that child too. (This needs the link's index; a link field that a role masks has no usable index, so a child written in that moment can be missed.)

#### Enforced links

A link with `"enforce": true` also works like a foreign key in the other direction: a document can only name a parent that exists.

```json
"customer_id": { "type": "string", "parent": { "tessellation": "customers", "on_delete": "cascade", "enforce": true } }
```

- A write that sets the link, or changes it, is refused with 422 `parent_missing` if the parent doesn't exist, or if the same request deletes it. A parent created in the same transaction counts.
- The check is part of the commit: the parent's version is read when the write is planned and checked again under the commit lock, so a parent deleted in between makes the write plan again and fail. A background job that checks a customer, then writes a message for it while the customer is being deleted, gets 422 instead of leaving a message behind; and a delete that starts after the message is in takes the message with it.
- A null or missing link isn't checked (make the field required to forbid it). Documents written before the link was enforced aren't checked until their link changes.
- Enforcing costs one read of the parent per write that sets or changes a link.

### The trash and the delete history

Each delete batch has a record in the delete history and its documents in the trash, in the same commit as the delete. Both replicate to every hex, so a replica that takes over can restore them.

| Request | Does |
| --- | --- |
| `GET /deletes` | The history, newest first: `{"batches", "total"}`. Filters: `by`, `tessellation`, `kind` (`delete`, `filter`, `transaction`, `folder`), `since` and `until` (epoch milliseconds), `limit`, `offset` |
| `GET /deletes/{batch}` | The record (`counts` per tessellation, `files`, `detached` links, the redacted `filter`, `restored_at`, `purged_at`) and `in_trash`: what's still there |
| `POST /deletes/{batch}/restore` | Puts back everything the batch removed, in one commit: documents, files and detached links. 409 if a document's ID exists again; `?skip_existing=true` restores the rest |
| `DELETE /deletes/{batch}` | Deletes the batch's trash for good |
| `GET /{tessellation}/_trash` | Deleted documents of a tessellation, each with `_deleted: {batch, at, by}` |
| `POST /{tessellation}/_trash/{id}/restore` | Puts one document back (not the rest of its batch) |
| `DELETE /{tessellation}/_trash/{id}` | Deletes one document's trash entry for good |
| `DELETE /{tessellation}/_trash` | Empties the tessellation's trash (needs `manage`) |

- Auditors see every batch; other users see their own, and the batches whose tessellations they can all read.
- Restoring needs `write` on the batch's document tessellations and `restore` on its files tessellations; purging needs `write` and `delete`.
- A document whose vault values are gone can't come back (409), since its tokens would open nothing. Vault entries are kept while a document holding them is in the trash, so this happens only after the values were removed some other way.
- A document comes back exactly as it was stored: its ID, fields, expiry and `_schema` stamp. It isn't validated against a newer schema version; the next background migration upgrades it.
- In the trash, masked fields stay sealed and tokenized fields stay tokens. The history keeps a delete's filter with the values tested against such fields replaced by `[redacted]`.
- With `storage.trash_days = 0`, deleted documents aren't kept: the history still records each delete, but it can't be restored. Files always go to the files trash (`files.trash_days`). A hex where either is 0 says so in its startup log, in `/status` (`storage.trash_warning`) and on the admin UI's Deletes page.
- Not deletes, so not in the trash or the history: TTL expiry, dropping a tessellation, and system tessellations.

Audit events (area `data`): `data.delete.filter`, `data.delete.folder`, `data.delete.cascade` (a single delete that took other documents with it), `data.delete.transaction` (a transaction that deleted more than one document), `data.restore` and `data.purge`. A plain delete of one document is in the history and the trash, not the audit trail.

## 6. Querying

### Filters

REST (listing, `_query`, `count`, `_update`), GraphQL, functions, stream sources and plugins share one filter language. A filter is a JSON object, and every condition in it must hold.

```json
{
  "status": "draft",
  "views": { "$gte": 10, "$lt": 1000 },
  "author.name": "Ada",
  "tags": "rust",
  "$or": [{ "featured": true }, { "pinned": true }]
}
```

| Operator | Meaning |
| --- | --- |
| a value, or `$eq` | Equal (`1` equals `1.0`; `null` also matches a missing field) |
| `$ne` | Not equal |
| `$gt`, `$gte`, `$lt`, `$lte` | Compare numbers, strings or booleans |
| `$in`, `$nin` | One of / none of an array of values |
| `$exists` | The field is present (`true`) or absent (`false`) |
| `$contains` | Substring of a string, or element of an array |
| `$startsWith`, `$endsWith` | String prefix or suffix |
| `$not` | Negates the operators inside it |
| `$and`, `$or`, `$not` (top level) | Combine filters |
| `$text` (top level) | Full-text search; see [section 7](#7-full-text-search-and-analyzers) |

Dotted paths reach into nested objects. A condition on an array field matches if any element matches. Numbers compare exactly: integers too large for a double (beyond 2^53) aren't rounded, so `9007199254740993` and `9007199254740992` are different values, in filters, sorting and indexes. Every operator can also be written with `_` instead of `$` (`_gte`, `_or`). Use that form inside GraphQL query text, where `$` marks a variable.

### Listing, sorting and paging

```bash
curl "http://localhost:7700/articles?limit=50"
curl -G http://localhost:7700/articles --data-urlencode 'filter={"published":true}' \
  --data-urlencode 'sort=-views,title' -d limit=25 -d offset=25

# The same as a JSON body, for long filters
curl -X POST http://localhost:7700/articles/_query -H "Content-Type: application/json" \
  -d '{ "filter": { "tags": "rust" }, "sort": [{ "field": "views", "descending": true }], "limit": 25 }'

curl -G http://localhost:7700/articles/count --data-urlencode 'filter={"published":false}'
```

- Pages hold up to 1,000 documents (default 100). Responses include `total`, the number of matches across all pages.
- `total=false` (query string) or `"total": false` (body) skips counting every match: `total` is `null`, and a filtered or sorted query stops reading once its page is full. Use it for large tessellations when you only need the page.
- Without `sort`, results come in ID order (creation order), and `next` goes in `after` for the next page. This cursor paging is stable under concurrent writes.
- With `sort`, page with `offset`. `sort` is `"-views,title"` (a leading `-` means descending, `+` ascending), the same as SQL writes it (`"views desc, title asc"`, with field names optionally in quotes or backticks), or an array of `{field, descending}`.
- Responses include `plan`: `{"indexes": [...], "scanned": n, "index_entries": m, "path", "estimated_rows", "millis"}` shows which indexes were used, how many documents were examined, and how many index entries were looked at to find them (candidates from the indexes, or entries walked in sort order; 0 without an index). `path` says how the query was answered (`id order`, `index lookup`, `index order`, `full scan` or `vector index`), `estimated_rows` how many matches the same query shape has averaged on this hex (null the first time), and `millis` the time it took. A caller whose role sees only some rows or fields gets null for `index_entries`, `estimated_rows` and `millis`, and for a sorted query also an empty `indexes` and a null `path`: these depend on rows it can't see. On a split lattice, `plan` lists each partition's own `plan`, rows and time (`partitions`), and the time of the whole fan-out.

### How a query runs

1. The planner looks for indexes that can narrow the candidates: equality, `$in`, ranges and `$startsWith` on field indexes, and `$text` on the text index. It intersects (for `$and`) or unions (for `$or`) their ID sets. With no usable index, every document in the tessellation is a candidate.
2. Each candidate is read (from memory, or from disk through the SSTable index) and the full filter is checked. Indexes only ever produce a superset, so results are identical with or without them.
3. Matches are sorted, then paged.

Sorting uses an index when the first sort key has a single-field index. HexDB walks that index in order, reading only planner candidates, and stops once the page is full; documents tied on the first key are ordered by the remaining keys. That applies to unfiltered queries, and to filtered ones run with `total=false`. A filtered query that needs `total` reads every match anyway, so it sorts in memory. Unfiltered pages without a sort read only the page itself, and their `total` comes from the maintained count.

The advisor records each query's shape for index suggestions; see [section 12](#12-indexes-and-the-query-advisor).

## 7. Full-text search and analyzers

`$text` takes a string. A document matches when every word of the query appears in it.

```bash
curl -X POST http://localhost:7700/articles/_query -H "Content-Type: application/json" \
  -d '{ "filter": { "$text": "replicated storage", "published": true } }'
```

With a text index, `$text` searches the indexed fields, and both the documents and the query go through the index's analyzer. Without one, it searches every string field with the standard analyzer (slower: every document is scanned). A tessellation has at most one text index, over one or more fields:

```bash
curl -X POST http://localhost:7700/tessellations/articles/indexes -H "Content-Type: application/json" \
  -d '{ "fields": ["title", "body"], "kind": "text", "analyzer": "english" }'
```

### Analyzers

An analyzer is a tokenizer followed by filters.

| Analyzer | Pipeline | Use it for |
| --- | --- | --- |
| `standard` (default) | letters and digits, lowercased | General text |
| `simple` | standard plus accent folding (café = cafe) | Text with accents |
| `whitespace` | split on spaces, lowercased | Codes like `a-1/b` |
| `keyword` | the whole value as one token, lowercased | Exact matching of short values |
| `english` | simple, minus common English words, stemmed | Prose: "running", "runs" and "run" all match |
| `ngram` | 3-letter pieces of each word | Matching parts of words |
| `autocomplete` | word prefixes of 2 to 15 letters | Search as you type |

Define more in `hexdb.toml` without code:

```toml
[analyzers.product_code]
description = "SKUs: the whole code and its prefixes"
tokenizer = "whitespace"                  # standard, whitespace or keyword
filters = ["lowercase", "edge_ngram:3:12"]
```

Filters: `lowercase`, `ascii_folding`, `stopwords`, `stem`, `ngram:MIN:MAX`, `edge_ngram:MIN:MAX`, `min_length:N`, `max_length:N`. Every hex in a lattice needs the same custom analyzers, because indexes replicate as definitions and each hex builds its own.

`GET /analyzers` lists analyzers. To try one:

```bash
curl -X POST http://localhost:7700/analyzers/_analyze -H "Content-Type: application/json" \
  -d '{ "analyzer": "english", "text": "Running the replicas" }'
# => { "index_tokens": ["run", "replica"], "query_tokens": [...], "pipeline": "..." }
```

The text index is an inverted index: each token maps to the set of document IDs that contain it. The index fingerprints its analyzer's definition, so changing a custom analyzer rebuilds the index at the next start instead of mixing old and new tokens.

## 8. GraphQL and gRPC

`POST /graphql` takes standard requests (`{"query", "variables", "operationName"}`) with the same credentials and permissions as REST. The admin UI's Queries page is the console.

```graphql
query Recent($filter: JSON) {
  documents(tessellation: "articles", filter: $filter, sort: [{ field: "views", descending: true }], limit: 25) {
    total
    next
    documents { id expiresAt data field(path: "author.name") }
  }
  count(tessellation: "articles", filter: { published: { _eq: false } })
}
```

| Queries | Mutations |
| --- | --- |
| `tessellations`, `tessellation(name)` with `documentCount`, `indexes` and `documents` | `insertDocument`, `insertDocuments` (atomic) |
| `document(tessellation, id)` | `replaceDocument`, `patchDocument`, `deleteDocument` |
| `documents(tessellation, filter, sort, limit, offset, after)`, `similar(tessellation, field, text \| vector, k, minScore, filter)` (see [Vector search](#vector-search)) | `updateDocuments(tessellation, filter, update, all)`, `deleteDocuments(tessellation, filter, all, dryRun, expect)` (atomic; see [Deleting](#deleting)) |
| `count(tessellation, filter)` | `createTessellation`, `deleteTessellation` |
| `aggregate(tessellation, filter, groupBy, aggregates, sort, limit, offset)` | `transaction(operations, idempotencyKey)` |
| `changes(after, tessellation, limit)` | `createIndex`, `dropIndex` |
| `users`, `user(idOrLogin)`, `roles`, `status` | |

- Document fields are exposed through the `JSON` scalar: `data`, `json`, or `field(path)`.
- Document mutations take an optional `idempotencyKey`. Replays are listed in `extensions.idempotentReplays`, and the HTTP response carries `Idempotent-Replayed: true`.
- Errors carry `extensions.code` (`UNAUTHENTICATED`, `FORBIDDEN`, `NOT_FOUND`, `INVALID_REQUEST`, `CONFLICT`, ...).
- `total` is counted only when the query selects it, so leave it out to make sorted and filtered pages cheaper.
- An index's `documents` and `keys` are nullable since 3.2.2 (they were `Int!`): null means the counts are withheld, because the caller's role sees only some rows or fields and they cover all of them. Null isn't zero: an empty index answers 0. Clients with generated types should generate them again from the current schema and handle null; a client that still expects `Int!` can fail on a restricted caller's answer.
- Requests are limited to depth 16 and complexity 10,000.
- Streams, functions, schemas and settings are REST-only.

### gRPC

The gRPC service `hexdb.v1.HexDB` is served on the API port, next to REST: requests with `content-type: application/grpc` go to it. It uses HTTP/2, over TLS when `[tls]` is configured (ALPN `h2`) and in clear text otherwise. Generate a client in any language from [hexdb_api/proto/hexdb/v1/hexdb.proto](hexdb_api/proto/hexdb/v1/hexdb.proto).

| RPC | Runs as |
| --- | --- |
| `Get`, `Delete` (`DocumentRef`) | `GET` / `DELETE /{tessellation}/{id}` |
| `Insert`, `Replace`, `Patch` (`Write`) | `POST /{tessellation}`, `PUT` / `PATCH /{tessellation}/{id}` |
| `Query`, `Aggregate` (`Body`) | `POST /{tessellation}/_query`, `/_aggregate` |
| `Sql` (`Body`) | `POST /sql` |
| `Publish` (`Body`) | `POST /streams/{name}/messages` |
| `Call` (`CallRequest`) | any REST call with a JSON body: `{ method, path, json }` |
| `Changes` (server streaming) | `GET /changes/stream` |
| `Subscribe` (server streaming) | `GET /streams/{name}/subscribe` |

```bash
grpcurl -plaintext -import-path hexdb_api/proto -proto hexdb/v1/hexdb.proto \
  -H "authorization: Bearer $KEY" \
  -d '{ "name": "articles", "json": "{\"filter\": {\"published\": true}, \"limit\": 10}" }' \
  localhost:7700 hexdb.v1.HexDB/Query
```

- **Every call is the REST request.** It runs through the same middleware as REST: authentication and its throttling, permissions, row filters and field masks, quotas and limits, the audit log and the request log. On a replica, writes go to the Overseer. The REST documentation applies to every option and reply.
- **JSON in, JSON out.** Documents, query bodies and replies are JSON text (`json` fields), so 64-bit integers keep their precision and new REST options work without a new proto. `Reply.status` is the REST status; a reply that isn't JSON (a file from `Call`) comes back in `body` with `content_type`, up to 64 MB (use REST for larger downloads).
- **Errors** become gRPC statuses with the REST message: 400 `INVALID_ARGUMENT`, 401 `UNAUTHENTICATED`, 403 `PERMISSION_DENIED`, 404 `NOT_FOUND`, 409 `ALREADY_EXISTS`, 410 `OUT_OF_RANGE`, 412 `FAILED_PRECONDITION`, 413, 429 and 507 `RESOURCE_EXHAUSTED`, 503 `UNAVAILABLE`, 504 `DEADLINE_EXCEEDED`. The REST error code (`not_found`, `quota_exceeded`, ...) is in the `hexdb-error` trailer, and `retry-after` is passed on.
- **Credentials** come only from the `authorization` metadata (`Bearer <API key or session token>`). Cookies are ignored, so a web page can't make calls with a visitor's session.
- **Feeds** send `Event { event, id, json }`: `change` events with the sequence number, or `message` events with the offset. Resume from the last `id` with `after`. `lagged` and `unauthorized` end the stream.

## 9. Aggregations

An aggregation groups the documents that match a filter and summarizes each group.

```bash
curl -X POST http://localhost:7700/orders/_aggregate -H "Content-Type: application/json" -d '{
  "filter": { "status": { "$ne": "cancelled" } },
  "group_by": ["customer.country"],
  "aggregates": {
    "orders":  { "$count": "*" },
    "buyers":  { "$countDistinct": "customer.id" },
    "revenue": { "$sum": "total" },
    "average": { "$avg": "total" },
    "largest": { "$max": "total" }
  },
  "sort": "-revenue",
  "limit": 10 }'
# => { "rows": [{ "customer.country": "US", "orders": 61, "buyers": 40, "revenue": 171234.5, ... }, ...],
#      "total_groups": 10, "matched": 351 }
```

| Operator | Result |
| --- | --- |
| `$count` | `"*"` counts documents; a field name counts documents where it isn't null |
| `$countDistinct` | Distinct values of a field |
| `$sum`, `$avg` | Over numeric values; others are ignored |
| `$min`, `$max` | Over numbers, strings or dates |

Each row holds the group-by fields and one column per aggregate. Without `group_by` there's a single row. `sort`, `limit` and `offset` apply to the groups. An aggregate over an array field uses each element (`$sum` adds them; `$countDistinct` counts distinct elements). An aggregation can produce up to 100,000 groups before `limit` and `offset` apply.

The filter uses indexes like a query. Grouping then runs in memory over the matches.

GraphQL: `aggregate(tessellation: "orders", groupBy: ["status"], aggregates: { n: { _count: "*" } }) { rows totalGroups matched }`.

## 10. SQL

`POST /sql` runs a SQL `SELECT` (joins, subqueries, `UNION`, `WITH`, expressions and functions included), or a [`DELETE ... WHERE`](#deleting-with-sql). Each table is read through the same query path as the REST API, so indexes, permissions, row filters and field masks apply the same way. BI tools and the [ODBC driver](#odbc) use it; the `hexdb sql` command prints its results as a table.

```bash
curl -X POST http://localhost:7700/sql -H "Authorization: Bearer $HEXDB_API_KEY" -H "Content-Type: application/json" -d '{
  "sql": "SELECT customer, COUNT(*) AS orders, SUM(total) AS revenue FROM orders WHERE status = ? GROUP BY customer HAVING COUNT(*) > 1 ORDER BY revenue DESC LIMIT 10",
  "params": ["paid"] }'
# => { "columns": [{ "name": "customer", "type": "string" }, { "name": "orders", "type": "integer" }, { "name": "revenue", "type": "number" }],
#      "rows": [["ada", 12, 4410.5], ["grace", 9, 3120]],
#      "next": null,
#      "translated": { "tessellation": "orders", "aggregate": { ... }, "having": "COUNT(*) > 1", "limit": 10 } }
```

```bash
HEXDB_TOKEN=... hexdb sql "SELECT customer, total FROM orders WHERE total > ? ORDER BY total DESC LIMIT 5" -p 100
```

**Request.**
- `sql`: one statement.
- `params`: values for `?` placeholders (numbered in order of appearance) or `$1`, `$2`, ... Every parameter must be used.
- `page_size`: rows per response, 1 to 10,000 (default 1,000).
- `cursor`: the previous response's `next`, to get the following page. Send the same statement and parameters with it.

**Response.**
- `columns`: each column's name and a type inferred from the page's values: `boolean`, `integer`, `number`, `string`, `json` (objects, arrays, or mixed types) or `null` (no values).
- `rows`: arrays of values in column order.
- `next`: a cursor, or null on the last page.
- `translated`: how the statement runs. A single-table statement becomes one query or aggregation, shown as its filter, sort and aggregation. Anything else shows `"executor": "general"` and the filter sent with each table read (`reads`). Use it to check which index a statement can use.

**Catalog.** SQL clients list tables and columns before they query:
- `GET /sql/tables` returns the tessellations the caller can read.
- `GET /sql/columns?table=orders` returns each column's `name`, `type`, `nullable` and `source`:
  - `id` comes first;
  - then the current schema's fields (`source: "schema"`; a nested rule such as `dims.width` lists `dims` as a `json` column);
  - then, unless the schema forbids other fields, the fields found in the first 100 documents (`source: "sample"`).
- Hidden fields of the caller's role aren't listed; masked ones are listed as strings.

**Two ways a statement runs.**
- **One query.** A `SELECT` from one tessellation in the shape below becomes a single query or aggregation, run where the data is. It uses indexes for its filter and sort, and pages through results with a cursor, so it handles any table size.
- **The general executor.** Everything else: joins, subqueries, `UNION` / `INTERSECT` / `EXCEPT`, `WITH`, and expressions over fields. Each table is read once through the query path, with the conditions in `WHERE` and `ON` that compare one table's field with a value sent along as that read's filter (so indexes apply). The rest runs in memory: hash joins on equality conditions, then filters, grouping, sorting and limits.
  - One read may return at most `limits.sql_max_rows` documents (100,000), and all of a statement's reads together at most `limits.sql_max_mb` (256 MB, measured as JSON). The rows it builds from them (joined rows, grouped rows, results) have a budget of the same size, so a statement holds at most about twice `limits.sql_max_mb`. A statement over either is refused with a message, never cut short: narrow it with `WHERE`, join on equal fields or select fewer columns.
  - The same limit, times 100, bounds the work a statement may do (rows read, compared and produced), which stops runaway joins without an equality condition.
  - Pages after the first run the statement again and skip the rows already returned.

The single-query shape:

| Clause | Supported |
| --- | --- |
| `SELECT` | `*`, fields (dotted paths such as `address.city`), values, `AS` aliases, `DISTINCT`; `COUNT(*)`, `COUNT(field)`, `COUNT(DISTINCT field)`, `SUM`, `AVG`, `MIN`, `MAX` |
| `FROM` | One tessellation, with an optional alias (`FROM orders o`, then `o.total`). `SELECT 1` works without `FROM` |
| `WHERE` | A field compared with a value (`=`, `<>`, `<`, `<=`, `>`, `>=`); `AND`, `OR`, `NOT`; `IN`, `NOT IN`; `BETWEEN`; `LIKE` and `NOT LIKE`; `IS [NOT] NULL`; `IS [NOT] TRUE` / `FALSE`; a boolean field on its own |
| `GROUP BY` | Fields, select aliases or positions (`GROUP BY 1`) |
| `HAVING` | Comparisons of group fields and aggregates with values, with `AND`, `OR`, `NOT`, `IN`, `BETWEEN`, `IS NULL` |
| `ORDER BY` | Fields, aliases, aggregates or positions, `ASC` / `DESC` |
| Paging | `LIMIT`, `OFFSET`, `LIMIT offset, count`, `FETCH FIRST n ROWS ONLY`, `TOP n` |
| Similarity | `ORDER BY SIMILARITY(field, 'text') DESC LIMIT k`, or a vector (`'[0.1, ...]'`, or a JSON array parameter); `SIMILARITY(...)` in the select list is the score. Needs a [vector index](#vector-search) on the field; `OFFSET` + `LIMIT` at most 100; no `GROUP BY` or aggregates; single table |

Notes:
- **Fields and values.**
  - `id` is the document ID. `SELECT *` returns `id` and then every field present in the page's documents, in the order they first appear. Metadata fields (`_schema`, `_expires_at`) are left out of `*` but can be selected by name.
  - Identifiers are case-sensitive, like field names. Quote names that aren't plain identifiers: `"order-date"`.
  - Dates are strings in HexDB: `placed_at >= '2026-01-01'` and `DATE '2026-01-01'` both compare as text, which works for ISO 8601 dates.
  - Equality on an array field matches any element: `tags = 'rust'`.
- **NULL rules.** Comparisons follow SQL's rules for NULL:
  - a comparison with NULL matches nothing (use `IS NULL`);
  - `x <> 1`, `NOT (x = 1)` and `x NOT IN (1, 2)` don't match documents where `x` is missing or null;
  - `SUM` of no values is NULL;
  - a missing field reads as NULL.
- **LIKE patterns.**
  - `%` matches any run of characters and `_` one character. `ESCAPE` makes the next character literal: `LIKE 'a!_%' ESCAPE '!'`.
  - Matching is case-sensitive; `ILIKE` ignores case.
  - Patterns with `%` only at the start or end become an index-friendly prefix, suffix or substring filter. Other patterns are checked in the general executor.
- **Aggregates.**
  - They follow [Aggregations](#9-aggregations), including the 100,000-group limit.
  - `HAVING` is evaluated over every group before paging.
  - `COUNT(*)` without `GROUP BY` uses the exact count, so it doesn't read the documents.
- **Access.**
  - Reading needs read permission on the tessellation.
  - A restricted role sees only its rows; its hidden fields come back as NULL and its masked fields masked.
  - Filtering, grouping or sorting by a hidden field is refused with 403, as in the REST API.
- **Replicas.** `POST /sql` is a read, so a replica answers it itself instead of forwarding it to the Overseer.

### EXPLAIN

`EXPLAIN SELECT ...` shows what a statement would read, without running it: each read with the filter pushed into it, the indexes it would use, and the rows those leave to read (every document without an index). `EXPLAIN ANALYZE SELECT ...` (or `EXPLAIN (ANALYZE) ...`) runs the statement and shows every step with the rows it produced and its time:

```bash
curl -X POST http://localhost:7700/sql -H "Content-Type: application/json"   -d '{"sql": "EXPLAIN ANALYZE SELECT c.name, SUM(p.total) FROM customers c JOIN purchases p ON p.customer = c.code GROUP BY c.name"}'
```

```
Query  (rows=2, time=1.912 ms)
  -> Inner join hash on 1 key(s)  (rows=3, time=0.064 ms)
    -> Scan customers (full scan)  (estimated rows=3, rows=3, time=0.512 ms, documents read=3)
    -> Scan purchases (full scan)  (estimated rows=4, rows=4, time=0.488 ms, documents read=4)
  -> Aggregate 1 key(s), 1 aggregate(s)  (rows=2, time=0.081 ms)
```

- The answer has one `QUERY PLAN` column with a line per step, so SQL clients and the JDBC and ODBC drivers show it as text, and a `plan` field with the same steps as a tree: `op`, `detail`, `estimated_rows`, `rows`, `millis`, `loops`, `indexes`, `documents_read` and `children`.
- Steps are listed in the order they run, each under the step that uses its rows. The reads come first, so a scan's time is its read and a join's time is the join alone; other steps' time includes the steps under them. A step that runs more than once, such as a correlated subquery, is shown once with `loops` and its rows and time summed.
- A statement the translation answers (one tessellation, no join) shows one read: its `path`, the documents read and the rows returned, for its first page.
- EXPLAIN works with SELECT statements, needs the same read permissions, and is answered by the hex it's sent to.
- A caller whose role sees only some rows or fields of a tessellation gets no estimates and no times for it, in EXPLAIN or in a query's `plan`: both grow with the rows it can't see.
- The Queries page in the admin UI has an Explain button that runs EXPLAIN ANALYZE and shows the plan as a table, marking steps whose rows are ten times off the estimate.

### Deleting with SQL

`DELETE FROM orders WHERE status = ? AND placed_at < ?` runs as [`POST /orders/_delete`](#deleting) would: one atomic delete batch, with what [cascades](#parent-links-and-cascading-deletes) from it, audited as `data.delete.filter` (with `"sql": true`) and restorable from the Trash page or `POST /deletes/{batch}/restore`. It needs the same permission (`write`, or `delete` on a files tessellation), and the caller's row filters apply.

```bash
curl -X POST http://localhost:7700/sql -H "Authorization: Bearer $HEXDB_API_KEY" -H "Content-Type: application/json" -d '{
  "sql": "DELETE FROM orders WHERE status = ? AND total < ?", "params": ["void", 5], "dry_run": true }'
# => { "columns": [], "rows": [], "next": null, "rows_affected": 0,
#      "delete": { "dry_run": true, "matched": 3, "deleted": { "orders": 3, "order_items": 7 }, "total": 10, ... },
#      "translated": { "delete": "orders", "filter": { "$and": [ ... ] } } }
```

- **The WHERE** is translated like a single-query `SELECT`'s, with the same NULL rules, parameters and table alias (`DELETE FROM orders o WHERE o.status = 'void'`). It must be expressible as a filter: comparisons of fields with values, `AND`, `OR`, `NOT`, `IN`, `BETWEEN`, `LIKE`, `IS NULL`. Subqueries, joins (`USING`) and expressions over fields are refused with a message, never guessed.
- **Every document** (no `WHERE`, or one that's always true such as `1 = 1`) needs `"all": true` in the request, as `_delete` does. The admin UI's console doesn't send it.
- **Request options**, as for `_delete`: `dry_run` (say what would go: `delete.matched`, the cascade per tessellation, a sample, children that would refuse it), and `expect` (refuse unless exactly that many documents and files would go, cascade included, so a preview-then-delete can't remove more than it showed). An `Idempotency-Key` header makes a retry answer the first delete again. `page_size` is ignored; `cursor` is for `SELECT`s.
- **Response:** no columns or rows; `rows_affected` is how many of the table's documents went (0 for a dry run), `delete` is `_delete`'s summary (the `batch`, `deleted` and `detached` per tessellation, `total`), and `translated` is the table and filter.
- **From the command line:** `hexdb sql "DELETE FROM orders WHERE status = ?" -p void --dry-run` says what would go; `--expect N` deletes only if exactly N would, and `--all` allows a delete without `WHERE`. It prints the batch to restore.
- `RETURNING`, `ORDER BY` and `LIMIT` in a `DELETE`, and deleting from several tables, aren't supported. The AI's tools and MCP stay read-only: their `sql` tool refuses `DELETE`.

### Joins, subqueries and expressions

```sql
-- Revenue per customer country, for paid orders, with customers who ordered nothing.
SELECT c.country, COUNT(o.id) AS orders, COALESCE(SUM(o.total + o.shipping), 0) AS revenue
FROM customers c
LEFT JOIN orders o ON o.customer = c.code AND o.status = 'paid'
GROUP BY c.country
HAVING COUNT(o.id) > 0
ORDER BY revenue DESC

-- Customers whose largest order is above their country's average.
WITH by_country AS (SELECT country, AVG(total) AS average FROM orders GROUP BY country)
SELECT name FROM customers c
WHERE (SELECT MAX(total) FROM orders o WHERE o.customer = c.code)
    > (SELECT average FROM by_country b WHERE b.country = c.country)
```

**Joins.**
- `[INNER] JOIN`, `LEFT [OUTER] JOIN`, `RIGHT [OUTER] JOIN`, `FULL [OUTER] JOIN` and `CROSS JOIN`, with `ON` or `USING (field, ...)`, and parenthesized joins. A comma join with its condition in `WHERE` (`FROM a, b WHERE a.x = b.y`) is an inner join.
- Equality conditions between the two sides make a hash join. Other conditions are checked pair by pair, which the work limit bounds.
- Every table in `FROM` needs a distinct name or alias. `alias.field` reads a table's field. An unqualified name reads the only table in `FROM`, or, with several, the one whose document has that field (two having it is an error: qualify it).
- `SELECT *` lists each table's columns in turn; `alias.*` lists one table's.

**Subqueries and set operations.**
- `x IN (SELECT ...)`, `EXISTS (SELECT ...)`, `x > ANY (SELECT ...)` / `ALL (...)`, and a subquery as a value (it must return at most one row and one column).
- Subqueries may refer to the outer query's tables by alias (correlated). Uncorrelated subqueries run once.
- Subqueries in `FROM` need an alias: `FROM (SELECT ...) AS t`, optionally naming its columns, `AS t (a, b)`.
- `WITH name [(columns)] AS (SELECT ...)` defines a table for the statement; each runs once. `WITH RECURSIVE` isn't supported.
- `UNION`, `INTERSECT` and `EXCEPT` (`MINUS`), each with or without `ALL`. Both sides need the same number of columns. A trailing `ORDER BY` names result columns or positions.

**Expressions,** anywhere a value can go (`SELECT`, `WHERE`, `ON`, `GROUP BY`, `HAVING`, `ORDER BY`):
- arithmetic `+ - * / %` (integers stay exact; `7 / 2` is `3.5`; dividing by zero is an error), `||` to join text;
- comparisons between fields, `IS [NOT] DISTINCT FROM`, `CASE`, `CAST(x AS type)` (integer, number, string, boolean, date, timestamp, json; `TRY_CAST` gives NULL instead of an error);
- text: `UPPER`, `LOWER`, `LENGTH`, `SUBSTRING`, `TRIM` / `LTRIM` / `RTRIM`, `CONCAT`, `REPLACE`, `LEFT`, `RIGHT`, `POSITION`, `LOCATE`;
- numbers: `ABS`, `ROUND`, `TRUNCATE`, `FLOOR`, `CEIL`, `MOD`, `POWER`, `SQRT`, `SIGN`, `EXP`, `LOG` (natural), `LOG10`, `PI`;
- NULLs: `COALESCE`, `IFNULL`, `NULLIF`;
- dates (ISO 8601 strings): `EXTRACT(part FROM x)` and `YEAR`, `QUARTER`, `MONTH`, `WEEK`, `DAY`, `DAYOFWEEK` (1 = Sunday), `DAYOFYEAR`, `HOUR`, `MINUTE`, `SECOND`, `DAYNAME`, `MONTHNAME`; `CURRENT_DATE`, `CURRENT_TIME`, `NOW()`. Dates run from the year 1 to 9999: later ones are refused as invalid. A leap second (`23:59:60`) counts as the first second of the next minute, here, in filters and in schedules.
- Aggregates take expressions (`SUM(price * quantity)`), and `DISTINCT` (`SUM(DISTINCT x)`). `GROUP BY` takes expressions too. In a grouped query, every selected expression must be grouped or inside an aggregate.
- `ORDER BY` takes expressions and `NULLS FIRST` / `NULLS LAST`. NULLs sort first ascending and last descending by default.

**Access.** Each table a statement reads, in joins, subqueries and `WITH` included, needs read permission, and each is read with the caller's row filters, hidden fields and field masks. A hidden field reads as NULL in expressions and a masked one as its masked string, and a filter on either sent with a read is refused with 403. System tessellations can't be read.

**Not supported.** These are refused with a message naming the part:
- window functions (`OVER`), `WITH RECURSIVE`, `NATURAL` joins, `LATERAL`;
- statements other than `SELECT` and [`DELETE`](#deleting-with-sql) (`INSERT`, `UPDATE`, DDL: write through the REST API or transactions).

## 11. Transactions

`POST /transactions` runs up to 1,000 operations across any user tessellations as one atomic write.

```bash
curl -X POST http://localhost:7700/transactions -H "Content-Type: application/json" -d '{ "operations": [
  { "op": "patch", "tessellation": "accounts", "id": "01J...A", "data": { "balance": 70 }, "if_match": { "balance": { "$gte": 30 } } },
  { "op": "patch", "tessellation": "accounts", "id": "01J...B", "data": { "balance": 35 } },
  { "op": "insert", "tessellation": "ledger", "data": { "from": "01J...A", "to": "01J...B", "amount": 30 } } ] }'
# => { "results": [{ "op": "patch", "id": "...", "version": 812, "document": {...} }, ...], "writes": 3 }
```

**Operations.** `get`, `check` (a precondition only), `insert`, `replace`, `patch`, `delete` and `delete_where`. Later operations see the effects of earlier ones.

`delete_where` takes a `filter` (or `"all": true`) instead of an `id`, and deletes every matching document, including ones earlier operations wrote; its result's `document` is `{"deleted": <count>, "ids": [...]}`. Deletes in a transaction cascade along [parent links](#parent-links-and-cascading-deletes) and are one delete batch, restorable in one step.

**Preconditions,** on any operation with an `id`:
- `if_version`: the document's version must equal this. `0` means it must not exist. Versions come back in every result and in the `ETag` header of `GET /{tess}/{id}`. A version is a number, except for a document whose slice has [moved to another partition](#partitioning): then it reads `"g.seq"` (how many times the slice has moved, and the sequence number), and `if_version` takes it as that string. A version read before a move never matches after it.
- `if_match`: the document must exist and match this filter.

**Outcomes.** A failed precondition returns 409 and a missing document 404. In both cases nothing is written. `Idempotency-Key` works as for other writes. A transaction needs read or write permission on each tessellation it touches. GraphQL: `transaction(operations: JSON!, idempotencyKey)`.

### How transactions work

HexDB uses optimistic concurrency control.

1. The operations run against a private view of the data, recording the version of every document they read and the writes they'd make.
2. At commit, under the engine's state lock, HexDB checks that none of the documents read has changed since. If one has, the transaction is planned again from step 1, up to a retry limit, after which it returns 409.
3. The writes get consecutive sequence numbers and go into the WAL as a single record. Recovery therefore replays all of a transaction or none of it.

Validating every read at commit makes transactions serializable for the documents they touch. Two concurrent read-modify-write transactions on the same document can't both succeed with stale data. Every other write path (replace, patch, delete, `_update`) uses the same mechanism.

## 12. Indexes and the query advisor

### Indexes

Indexes speed up filtered queries, counts, aggregations and `_update`. They never change results.

| Kind | Covers | Answers |
| --- | --- | --- |
| Field | One field or several (composite), optionally `unique` | Equality, `$in`, ranges and `$startsWith` on the first field; equality on all fields together. Array values index each element. A document that would have more than 1,000 keys in one index (a long array, or arrays multiplied in a composite) isn't indexed by it and is checked on every lookup instead, so it's never missed; a unique index refuses such a document |
| Text | One or more string fields, with an analyzer; at most one per tessellation | `$text` |
| Vector | One field holding a vector (an array of numbers), optionally filled from source fields by the embeddings provider | Similarity searches (`near`); see [Vector search](#vector-search) |

```bash
curl -X POST http://localhost:7700/tessellations/orders/indexes -H "Content-Type: application/json" -d '{ "fields": ["status"] }'
curl -X POST http://localhost:7700/tessellations/orders/indexes -H "Content-Type: application/json" -d '{ "fields": ["customer.country", "status"] }'
curl -X POST http://localhost:7700/tessellations/customers/indexes -H "Content-Type: application/json" -d '{ "fields": ["email"], "unique": true }'
curl http://localhost:7700/tessellations/orders/indexes
curl -X DELETE http://localhost:7700/tessellations/orders/indexes/status
```

Creating an index builds it from every document before the request returns. A write that would duplicate a unique key fails with 409. The `id` (primary key) needs no index.

**How they work.**
- A field index is an ordered map from encoded values to sets of document IDs. The encoding sorts numbers, strings and booleans correctly, which is what makes range scans possible.
- Writes update indexes inside the commit, under the same lock, so a query always sees its own writes.
- Definitions are stored in the encrypted catalog. Contents live in memory.
- After each flush and at shutdown, each index is saved as an encrypted snapshot (`indexes/<tess>/<name>.hxi`) with the sequence number it reflects. At startup the snapshot is loaded and brought up to date from SSTables written after it. An index without a usable snapshot is rebuilt from every document.
- Indexes replicate as definitions; each hex maintains its own contents.

### Vector search

A vector index finds the documents most similar in meaning to a piece of text or to a vector: semantic search over documents, and retrieval for the AI chat, MCP and A2A. It's an index type, not a separate store, so searches see the same documents, permissions, row filters and field masks as every other query.

```bash
# Vectors you compute yourself (any model): an array of numbers in a field.
curl -X POST http://localhost:7700/tessellations/articles/indexes -H "Content-Type: application/json" \
  -d '{ "kind": "vector", "fields": ["embedding"], "dimensions": 1536 }'

# Or let HexDB embed source fields with the lattice's embeddings provider.
hexdb config set ai.embeddings.provider voyage
hexdb config set ai.embeddings.api_key            # prompts
curl -X POST http://localhost:7700/tessellations/articles/indexes -H "Content-Type: application/json" \
  -d '{ "kind": "vector", "fields": ["embedding"], "source": ["title", "body"] }'

# The 5 articles nearest to a text (or "vector": [...]), among published ones.
curl -X POST http://localhost:7700/articles/_query -H "Content-Type: application/json" \
  -d '{ "filter": { "status": "published" }, "near": { "field": "embedding", "text": "storage engines for edge devices", "k": 5 } }'
```

- **Definition.** `kind: "vector"`, one field, and optionally `dimensions` (1-4096; otherwise the first vector stored sets it), `metric` (`cosine`, the default, or `dot`), `quantization` and `source` (up to 8 fields to embed; `$image` for a file's picture, see below). A vector is an array of numbers, or an object with one under `vector`. Vectors of the wrong size aren't indexed.
- **Memory.** The index holds 4 bytes per dimension per document, plus the graph (about 200 bytes per document). With `quantization: "int8"` it holds 1 byte per dimension and a 4-byte scale instead, a quarter of the memory (1536 dimensions: 6 KB down to 1.5 KB per document). The ranking is then approximate (recall in tests is over 85% at k = 10 before rescoring), but every result is rescored exactly from the document's own vector, so `_score` and the order of what's returned are exact.
- **Searching.** `POST /{tessellation}/_query` with `near: { field, vector | text, k, min_score }` returns the `k` (1-100, default 10) nearest documents that match `filter`, best first, each with `_score` (cosine similarity, -1 to 1, or the dot product). It takes no `sort`, `limit`, `offset` or `after`; `fields` works. GraphQL has `similar(tessellation, field, text | vector, k, minScore, filter)`, and the AI tools have `similar` (chat, MCP and A2A answer "find notes about ..." by meaning). `_score` is ignored when a document is written back. In SQL: `SELECT title, SIMILARITY(embedding, 'edge storage') AS score FROM articles WHERE status = 'published' ORDER BY SIMILARITY(embedding, 'edge storage') DESC LIMIT 5` (see [SQL](#10-sql)).
- **How it searches.** Up to 2,000 vectors, every vector is scored (exact). Beyond that, an HNSW graph (16 links per vector, 32 on the bottom layer) finds the nearest. When other indexes answer the filter (with the caller's row filter), only their candidates are searched: up to 20,000 are ranked exactly by their vectors, and more are searched in the graph with only them counting as results. So a narrow filter, such as one customer's documents, costs about as much as its own matches, not every nearer document it excludes. A filter no index answers is checked on the nearest documents as they're found, and the search widens until `k` pass or every vector has been considered, so it stays correct but costs more: index the fields such filters use. Removed vectors are skipped, and the graph is rebuilt once they outnumber the live ones. Snapshots and startup work as for other indexes.
- **Auto-embedding.** With `source`, a write whose source text changed queues the document. On the Overseer, a background task embeds the queue in batches of 64 and writes `{"vector": [...], "model": "...", "source_hash": "..."}` into the field, as a guarded update: a document changed meanwhile is embedded again. Writes that leave the source text alone cost nothing, and vectors a client writes as plain arrays are kept. Changing `ai.embeddings.model` rebuilds these indexes and re-embeds every document. `/status` shows `embeddings`: the model, documents waiting, and the last error (failures retry every minute). Text is cut to 16,000 characters per document.
- **Searching by text** embeds the text first (`ai.embeddings.*`). The asking user's tokens count against `ai.embeddings.user_daily_tokens` (200,000 a day by default), and every embedding counts against the monthly budget (`ai.monthly_token_budget`, as `embeddings` and `embeddings.query`).
- **Providers.** `ai.embeddings.provider` is `same` (the chat provider and its key), `openai`, `voyage`, `azure_openai`, `github`, `openai_compatible` (Ollama, LM Studio, vLLM) or `none`. Anthropic has no embeddings API; with Claude for chat, use Voyage AI (Anthropic's recommended embeddings provider). Default models: `text-embedding-3-small` (OpenAI, GitHub Models) and `voyage-3.5` (Voyage). Others need `ai.embeddings.model` and, for Azure and OpenAI-compatible servers, `ai.embeddings.base_url`.
- **Files.** In a files tessellation, embed `meta.text` (extracted body text) with the name and description to search documents by meaning; see [Finding files](#finding-files).
- **Pictures.** In a files tessellation, the source `$image` embeds each file's thumbnail (every picture and video gets one) together with the other source fields, so a search by text finds pictures by what they show ("a red bicycle by a canal"). It needs a multimodal embeddings model, which puts pictures and text in the same space: `ai.embeddings.provider voyage` with `ai.embeddings.model voyage-multimodal-3`. Searches by text then go to the same model. Other models can't embed pictures: the index's documents wait, and `/status` (`embeddings.last_error`) says why. A file whose thumbnail changes is embedded again.

```bash
hexdb config set ai.embeddings.provider voyage
hexdb config set ai.embeddings.model voyage-multimodal-3
curl -X POST http://localhost:7700/tessellations/photos/indexes -H "Content-Type: application/json"   -d '{ "kind": "vector", "fields": ["embedding"], "source": ["$image", "name", "description"] }'
```
- **Privacy.** Auto-embedding sends the source fields' text to the embeddings provider, so choose source fields accordingly. A vector field covered by a mask is sealed like any masked field and not indexed, and a caller can't search a field hidden from or masked for them.

### The query advisor

HexDB keeps a summary of the queries each tessellation receives. For each query shape (which fields are tested for equality or ranges, sorted on, or searched as text) it records how often the shape runs, how many documents it reads, how many it returns, and which indexes it used.

```bash
curl http://localhost:7700/tessellations/orders/advice
curl "http://localhost:7700/tessellations/orders/advice?ai=true"
```

The rule-based suggestions are:

- An index for a frequent query that reads many more documents than it returns. Equality fields come first, then one range field, in the order the planner uses them.
- An index for a frequent query that sorts without one.
- A text index for `$text` searches that run without one.
- Dropping indexes no query has used. Unused indexes still cost write time.

Small tessellations get no index suggestions, because scanning them is already cheap.

`GET /queries/shapes?limit=50` lists the shapes that cost this hex the most time, across the tessellations the caller manages: each shape's description, how often it ran, its total, average and slowest time, documents read and returned per run, and the indexes it used. Each hex records the queries it answers, for 30 days. The admin UI shows it on the Query Performance page.

With `?ai=true` and an AI provider configured (see [AI](#ai)), HexDB also asks the model for a second opinion and returns its suggestions separately (`source: "ai"`). It sends:
- the query shapes;
- the existing indexes;
- the field names and types of a sample of documents.

It never sends field values.

Before 1.6 the advisor read an Anthropic key from the environment variable named by `[ai] api_key_env` in hexdb.toml. That still works while `ai.provider` is `none`, for the advisor only; set the provider in the lattice configuration instead.

Query statistics are kept per hex and saved with the metrics history (`query-stats.hxe`), so they survive restarts. Shapes not seen for 30 days are dropped. Needs `manage` on the tessellation.

## 13. Schemas

A tessellation is schemaless until a schema is registered. A schema is a numbered version: the fields documents may or must have, and, from version 2 on, the migration from the previous version.

```bash
curl -X POST http://localhost:7700/tessellations/orders/schemas -H "Content-Type: application/json" -d '{
  "fields": {
    "customer": { "type": "string", "required": true },
    "total":    { "type": "number", "required": true, "min": 0 },
    "status":   { "type": "string", "default": "new", "enum": ["new", "paid", "shipped"] }
  },
  "additional_fields": true
}'
```

**Field rules:**
- `type`: `string`, `number`, `integer`, `boolean`, `object`, `array` or `any`.
- `required`, `nullable`, `default` and `enum`.
- `min` and `max` (numbers), `min_length` and `max_length` (strings and arrays).
- `description`.
- `tokenize`: `one_way` or `vault` (string fields only, without `enum`): the value is replaced by a token on write. See [Tokenization](#tokenization).
- `parent`: `{tessellation, on_delete, enforce}` (string fields only, not tokenized): the field holds the ID of the document that owns this one, `on_delete` (`cascade`, `restrict` or `detach`) says what happens to this one when that document is deleted, and `enforce: true` refuses writes that name a parent that doesn't exist. See [Parent links and cascading deletes](#parent-links-and-cascading-deletes).

Field names are top-level names or dotted paths. With `"additional_fields": false`, documents can't have other fields.

**Writes.**
- Each write is validated against the current version. A write that doesn't fit fails with 422 `schema_violation`, listing every problem.
- Missing fields with a `default` are filled in.
- Each document records the version it was written with in `_schema`.

**New versions** carry a migration, a list of steps:

```json
{
  "fields": { "...": "..." },
  "migration": [
    { "rename": { "from": "amount", "to": "total" } },
    { "copy": { "from": "customer", "to": "billing_name" } },
    { "remove": "legacy_flag" },
    { "set_default": { "field": "currency", "value": "USD" } },
    { "convert": { "field": "zip", "to": "string" } },
    { "function": { "name": "split_name", "undo": "join_name" } }
  ]
}
```

**Function steps** run a function over the documents, for changes the built-in steps can't express:
- It runs once per batch (up to 200 documents in the background migration, one when a document is upgraded on write).
- It gets `documents` (the documents as they are at that step) and returns them migrated, in order: `{"documents": [...]}` or the array itself.
- A script reads them as `migration.documents` on stdin, along with `tessellation`, `from_version` and `to_version`. Other kinds receive them through a `documents` parameter.
- It runs as the user who registered the version.
- `undo` names the function that reverses it, which a rollback needs.

```python
# split_name: {"name": "Ada Lovelace"} -> {"first": "Ada", "last": "Lovelace"}
import json, sys
docs = json.load(sys.stdin)["migration"]["documents"]
for d in docs:
    d["first"], _, d["last"] = d.pop("name").partition(" ")
print(json.dumps({"documents": docs}))
```

A function can change anything, so HexDB can't prove a version with a function step compatible up front. Run `POST .../schemas/check` first: it runs the migration, function included, on the existing documents and reports any that wouldn't fit. The background migration validates every document too, and reports those that don't fit.

**Compatibility.** Like a schema registry, HexDB requires each version to be compatible with the previous one: every document valid under the old version, once migrated, must be valid under the new one. Changing a field's type needs a `convert` step. Adding a required field needs a `default` or a `set_default` step. An incompatible version is refused with an explanation. `POST .../schemas/check` checks a candidate without registering it. It reports compatibility and how many existing documents wouldn't fit after migrating (checking up to 100,000), with examples.

**Migration.** After a version is registered, HexDB rewrites existing documents in the background, in batches. `GET /tessellations/{name}/schemas` shows all versions and the migration's progress (migrated, unchanged, failed, with examples of failures). A migration interrupted by a restart resumes. Until it finishes, a document not yet migrated is upgraded when it's written, and reads can return documents of either version (check `_schema`). Documents written without `_schema` count as the current version.

**Starting from the documents.** `GET /tessellations/{name}/schemas/infer` reads up to 1,000 of a tessellation's documents and returns a first schema they all fit: every top-level field with the one type its values share (`number` for a mix of integers and other numbers, `any` for anything more mixed), `nullable` where a null was seen, nothing required, and other fields allowed. Registered as it is, it changes no write that works today. `present` counts the documents with each field, to decide which to make required. The admin UI's schema editor starts from it on a tessellation without a schema, and from the current version otherwise.

**Saving a version to apply later.** `PUT /tessellations/{name}/schemas/pending`, with the same body as registering a version, checks it the same way and keeps it without applying it: writes keep following the current version and no migration starts. Saving again replaces it. `GET .../schemas` shows it as `pending`, with the version number it would get and, if a version registered since makes it no longer fit, why. `POST .../schemas/pending/apply` registers it and starts its migration (its migration functions run as whoever applies it); `DELETE .../schemas/pending` discards it. The admin UI's Schemas page does the same with **Save and apply now** or **Save, apply later**; it checks the version first, refuses one that isn't compatible, and asks before saving one that some existing documents wouldn't fit.

**Rollback.** `POST /tessellations/{name}/schemas/rollback` with `{"to": 2}` registers a new version that restores version 2's fields. Its migration is the inverse of every version after 2, newest first:

| Step | Undone by |
| --- | --- |
| `rename {from, to}` | `rename {to, from}` |
| `copy {from, to}` | `remove to` (unless version 2 has that field) |
| `convert {field, to}` | `convert` back to the field's type before that version |
| `function {name, undo}` | `function {undo, name}`; a function step without `undo` can't be rolled back automatically |
| `remove`, `set_default` | nothing: removed data is gone |

History stays linear: the rollback is a new version (`"restores": 2`), checked for compatibility like any other, and existing documents migrate to it in the background. When a removed field is required again, the rollback is refused with an explanation. Add steps that fill the gap: `{"to": 2, "migration": [{"set_default": {"field": "name", "value": "unknown"}}]}`. The extra steps run after the inverse ones.

`DELETE /tessellations/{name}/schemas` removes the schema, and the tessellation becomes schemaless. Schema changes need `manage` on the tessellation.

## 14. Change data

### The change feed

Every committed write to a user tessellation is published, in order, once it's durable:

```json
{ "seq": 831, "timestamp": 1760000000000, "op": "put", "tessellation": "orders", "id": "01J...", "document": { "...": "..." } }
```

`op` is `put`, `delete` or `drop_tessellation`. `event` says more: `insert` (the put created the document), `update`, `delete` or `drop_tessellation`. `seq` is the write's sequence number, which increases across the whole hex. A change made by a trigger has `trigger` (its name).

```bash
curl "http://localhost:7700/changes"                                 # current position: {"changes": [], "last_seq": 830, ...}
curl "http://localhost:7700/changes?after=830&wait=30"               # long poll (up to 60 s); pass last_seq back as after
curl "http://localhost:7700/changes?after=830&tessellation=orders&limit=100"
curl -N "http://localhost:7700/changes/stream?after=830"             # Server-Sent Events: event: change, id: <seq>
websocat "ws://localhost:7700/changes/ws?after=830" -H "Authorization: Bearer $KEY"   # the same over a WebSocket
```

SSE clients resume after a reconnect from the `Last-Event-ID` header. WebSocket clients pass the last `id` they saw as `after`. Each WebSocket text frame is one event, `{"event": "change", "id": "831", "data": { ...the change... }}`; the server pings every 15 seconds and ignores anything the client sends but a close. The `lagged` and `unauthorized` events end the feed in both forms. A WebSocket signed in with the session cookie must come from the server's own pages (its `Origin` must match), so another site can't open one with a visitor's cookie; API keys and bearer tokens have no such check. A user sees only changes to tessellations they can read; system tessellations are left out. GraphQL: `changes(after, tessellation, limit) { changes lastSeq }`.

### Change history

The most recent 10,000 changes are kept in memory. Older ones come from the change history on disk. When the WAL retires a segment after a flush, the segment moves to `wal/archive/` instead of being deleted. The archive is never replayed into the database; it's read only to answer older positions. It is pruned to `storage.change_history_hours` (24) and `storage.change_history_mb` (512). Set `change_history_hours = 0` to keep none.

The response's `available_after` is the oldest position that can still be resumed. A position older than the history returns 410 `history_expired`. When that happens, re-read the data you need and continue from a fresh `last_seq`.

The change history serves:
- replicas catching up after being away;
- plugins resuming from their saved position;
- `/changes` clients that store their own cursor.

### Choosing a mechanism

| Need | Use |
| --- | --- |
| A script that reacts to changes and remembers where it was | `/changes` with a stored `last_seq`, or SSE |
| Several independent consumers, each with a server-side position | A stream with a tessellation source and consumer groups |
| Push to Kafka, Kinesis, a webhook, a SIEM | A plugin, or a stream destination for webhooks |

## 15. Streams

A stream is a named, ordered log of messages kept for `retention_hours`.
- Producers publish messages.
- Consumers read them in order by offset (the message ID, a ULID). A consumer can track its own offset, belong to a consumer group whose committed offset HexDB keeps, or subscribe live.

```bash
curl -X POST http://localhost:7700/streams -H "Content-Type: application/json" -d '{
  "name": "order-events",
  "description": "Paid orders",
  "retention_hours": 72,
  "sources": [{ "tessellation": "orders", "filter": { "status": "paid" }, "ops": ["put"] }],
  "destinations": [{ "kind": "webhook", "url": "https://example.com/hooks/orders", "headers": { "Authorization": "Bearer ..." }, "batch_size": 100 }]
}'

# Publish one message or an array; returns their offsets
curl -X POST http://localhost:7700/streams/order-events/messages -H "Content-Type: application/json" \
  -d '{ "payload": { "order": "01J..." }, "key": "customer-17", "headers": { "source": "checkout" } }'

# Read in order; long-poll with wait (seconds)
curl "http://localhost:7700/streams/order-events/messages?after=01J...&limit=100&wait=20"

# As a consumer group: read from the group's committed offset, then commit
curl "http://localhost:7700/streams/order-events/messages?group=billing&limit=100"
curl -X POST http://localhost:7700/streams/order-events/groups/billing/commit -H "Content-Type: application/json" -d '{ "offset": "01J..." }'

# Live, as Server-Sent Events, or over a WebSocket ({"event": "message", "id": <offset>, "data"} frames)
curl -N "http://localhost:7700/streams/order-events/subscribe?group=billing"
websocat "ws://localhost:7700/streams/order-events/ws?group=billing" -H "Authorization: Bearer $KEY"
```

**Sources** turn a tessellation's committed changes into messages, optionally filtered and limited to some operations. They start at the stream's creation and keep their position across restarts.

**Destinations** POST batches of messages to a webhook. Each destination has its own offset and retries until the webhook answers 2xx. Delivery is at-least-once, so receivers should be idempotent (use the offset).
- A destination must resolve only to public addresses, checked when the stream is saved and again before each delivery (connecting to the checked address, without following redirects), so whoever manages a stream can't make the server call services inside your network. An administrator can set `streams.private_networks` in the lattice config for receivers on the same network.
- Put credentials in `headers`, not in the URL (a URL with a user name or password is refused).
- Header values, and the URL's query values, are never shown back, to anyone: they read as `********`. Sending a configuration back with `********` keeps the stored value, so a stream can be read, edited and saved; send a new value to change one.

`GET /streams/{name}` shows the configuration, each source's and destination's deliveries and last error, and each consumer group's offset and pending count. `PUT` changes the configuration and `DELETE` removes the stream with its messages.

**Consumer groups.** A commit moves a group's offset forward only, and only to a message of the stream (or one already past its retention). Group names starting with `__` are reserved: sources and destinations keep their own positions as `__source:<n>` and `__destination:<n>`.

**Permissions** use the resource name `stream:<name>` in role grants:
- `read` to consume;
- `write` to publish;
- `manage` to configure.

Creating a stream needs `manage` on its name. A grant on `*` covers every tessellation and every stream.

**In the admin UI**, opening a stream on the Streams page subscribes to it (Server-Sent Events, as your own code would), so new messages appear as they're published; "Subscribe from your code" shows each way to consume it (SSE, WebSocket, reading in order, a consumer group, a webhook) and to publish, filled in with the hex's address and the stream's name.

**Storage.** Messages are documents in the system tessellation `_stream_<name>`, so they're encrypted, replicated, and expire by TTL. Configurations live in `_streams` and offsets in `_stream_offsets`. Sources and destinations run on the Overseer.

### Queues

A stream gives every consumer group every message. A queue gives each message to one consumer at a time, for work that should be done once: a consumer receives messages, each leased to it for the queue's visibility timeout, and acknowledges each when it's done. A message that isn't acknowledged in time comes back for another consumer; after `max_receives` tries it moves to the queue's dead-letter queue (or is dropped and logged without one).

```bash
curl -X POST http://localhost:7700/queues -d '{ "name": "dead" }'
curl -X POST http://localhost:7700/queues -d '{ "name": "thumbnails", "visibility_seconds": 60, "max_receives": 5, "dead_letter": "dead", "retention_hours": 96 }'
curl -X POST http://localhost:7700/queues/thumbnails/messages -d '{ "messages": [{ "body": { "file": "a.jpg" } }, { "body": "later", "delay_seconds": 300 }, { "body": "once", "dedupe_key": "job-42" }] }'
curl -X POST http://localhost:7700/queues/thumbnails/receive -d '{ "max": 10, "wait_seconds": 20 }'
# -> { "messages": [{ "id", "receipt", "body", "receives", "sent_at" }] }
curl -X POST http://localhost:7700/queues/thumbnails/ack -d '{ "receipts": ["01J...abc"] }'                  # done: deleted
curl -X POST http://localhost:7700/queues/thumbnails/nack -d '{ "receipts": ["..."], "delay_seconds": 30 }'  # give it back
curl -X POST http://localhost:7700/queues/thumbnails/extend -d '{ "receipts": ["..."], "visibility_seconds": 120 }'
curl http://localhost:7700/queues/thumbnails      # configuration and counts: ready, in_flight, delayed
```

- **Counts** (`ready`, `in_flight`, `delayed`, `oldest_sent_at`, and `as_of`, when they were counted) come from the Overseer's index. Asked again within a second with nothing changed in the queue, the same counts are answered, so dashboards polling a queue add no work; any send, receive or acknowledgement makes the next answer a fresh count. While an operation holds the queue's index for long (a slow commit), the Overseer answers its last counts, up to a minute old, rather than reading every message. A replica, which has no index, reads the messages, at most once a second per queue.

- **Receiving** leases up to `max` (100) ready messages; `visibility_seconds` overrides the queue's timeout for this call, and `wait_seconds` (up to 20) waits for messages to arrive (long polling).
- **Receipts** are new for every lease. Acknowledging, releasing or extending takes up to 100 receipts per call; more is refused (400) with nothing changed. Acknowledging, releasing or extending with a receipt whose lease ran out (the message went to another consumer) does nothing and counts as `stale`.
- **Sending** takes up to 100 messages, each a JSON `body` of at most 256 KB, optionally delayed (`delay_seconds`, up to 15 minutes) or de-duplicated (a `dedupe_key` sent again within 5 minutes is skipped; its ID comes back `null`). The key is stored with the message in one commit, so it holds across restarts and failovers, and counts only if the message was stored; a key repeated within one send is skipped the same way.
- **One commit per call.** A send, receive, acknowledgement, release or extension stores all the messages it names in one commit (one write to disk), so it either takes effect for all of them or for none, and a batch costs about what one message does. A receipt given twice in one call counts once.
- **Dead letters.** A move to the dead-letter queue is one commit, so a message is always in exactly one of the two queues. Dead-letter queues can't form a cycle (a queue's dead-letter chain can't lead back to it).
- **Delivery** is at least once: a consumer that dies before acknowledging leaves the message to come back, so make handlers idempotent. Order is roughly first in, first out, not strict.
- **Permissions** use `queue:<name>` in role grants: `write` to send, `read` to receive, acknowledge, release and extend, `manage` to create, change and delete. Changes are audited (`queue.create`, `queue.update`, `queue.delete`).
- **Storage.** Messages are documents in `_queue_<name>` (encrypted, replicated, kept for `retention_hours`). Every queue call but the `GET`s changes messages, so it runs on the Overseer (replicas forward them); the Overseer keeps an index of when each message is next ready in memory and rebuilds it from the documents after a failover, or after a call that ended (a timeout, a client gone) between writing a message and updating the index. De-duplication keys are documents in `_queue_dedupe`, kept for 5 minutes. The admin UI's Queues page shows each queue's counts, sends messages, and receives them as a worker would: each received message shows its lease counting down, with Acknowledge and Release. "Use it from your code" gives the same steps in curl and Node.js, filled in with the hex's address and the queue's name.

## 16. Files

A files tessellation stores files of any kind: photos, audio, video, Photoshop and Illustrator files, office documents, archives. Each file is a document describing it, so everything that works on documents works on files: filters, full-text search, aggregations, SQL, GraphQL, roles, row filters, field masks, the change feed and replication. The bytes live in a separate chunk store, compressed when that helps, encrypted, split across the six vertices, and copied to every hex in the lattice.

HexDB reads what each file says about itself (EXIF, IPTC, XMP, ID3, Vorbis comments, QuickTime, Matroska, Broadcast WAV, PDF and Office properties, and more) into the file's document, so files can be found by camera, artist, place, date or the words inside them.

### Creating a files tessellation

```bash
curl -X POST http://localhost:7700/tessellations -H "Content-Type: application/json" \
  -d '{ "name": "media", "kind": "files" }'
```

It starts with two indexes: `path_name` (unique on folder and name) and `search` (a text index over `name`, `path`, `tags`, `description` and `meta`). The admin UI's Tessellations page creates one with "Holds: Files"; its Files page browses, uploads, previews and searches them.

Permissions: `read` lists, searches and downloads; `write` edits names, folders, tags and descriptions; `upload`, `delete` and `restore` add, trash and restore files. Creating a files tessellation needs `write` and `upload`. A role's `folders` restriction limits any of these to some folders; see [Row filters and field masks](#row-filters-and-field-masks).

### Uploading

```bash
curl -X PUT --data-binary @IMG_0042.jpg \
  "http://localhost:7700/media/_files/2024/Iceland/IMG_0042.jpg?modified=2024-06-01T12:30:45Z"
```

- The path after `_files/` is the folder and the file name. `201` creates a file; `200` adds a version to the file already at that path. Uploading content identical to the current version stores nothing and answers `200` with `X-HexDB-Unchanged: true`.
- `?modified=` and `?created=` take RFC 3339 times or epoch milliseconds (default: now).
- The content type is taken from the file's first bytes, then its name's extension, then the `Content-Type` header, then `application/octet-stream`.
- Names are 1-255 bytes without `/`, `\`, control characters, `.` or `..`. Folders are stored as `/a/b/` (at most 64 levels and 1,024 bytes); `/` and `\` both separate them.
- Uploads stream; the request size and time limits don't apply. `files.max_file_mb` and `storage.disk_mb` do (413 and 507).
- Uploads sent to a replica are streamed on to the Overseer.

**Resumable uploads**, for large files and unreliable connections:

| Request | Does |
| --- | --- |
| `POST /media/_uploads` `{"path", "size"?, "content_type"?, "modified"?, "created"?}` | Starts a session: `{"id", "path", "offset": 0, "size", "expires_at"}` |
| `PATCH /media/_uploads/{id}?offset=N` (or `Upload-Offset: N`) | Sends the next part, raw, starting at byte N. A part at the wrong offset gets 409 |
| `GET /media/_uploads/{id}` | Where the session is, to resume after a failure |
| `POST /media/_uploads/{id}/complete` | Creates the file (or its new version), as an upload would |
| `DELETE /media/_uploads/{id}` | Abandons the session |

Sessions expire after a day. Only the user who started one (or an administrator) can continue it. The admin UI, the CLI and the drivers use sessions in 8 MB parts for files of 16 MB and more.

### The file document

```json
{
  "id": "01JZ...", "name": "IMG_0042.jpg", "path": "/2024/Iceland/",
  "size": 4823112, "content_type": "image/jpeg", "sha256": "9f2c...",
  "version": 2, "versions": [{ "version": 1, "size": 4810022, "sha256": "...", "uploaded_at": "...", "uploaded_by": "ada", ... }],
  "created_at": "...", "modified_at": "...", "uploaded_at": "...", "uploaded_by": "ada",
  "content": { "manifest": "<chunk ID>", "chunks": 3, "compressed": false },
  "thumbnail": { "chunk": "<chunk ID>", "width": 320, "height": 213, "content_type": "image/jpeg" },
  "meta": { "title": "Glacier Lagoon", "taken_at": "2024-06-01T12:30:45", "width": 6240, "height": 4160,
            "camera": { "make": "FUJIFILM", "model": "X-T5" }, "gps": { "lat": 64.0784, "lon": -16.2306 },
            "keywords": ["iceland", "ice"], "exif": { ... }, "iptc": { ... }, "xmp": { ... } },
  "extract": { "status": "done", "version": 1, "extractors": ["exif", "iptc", "image", "xmp", "thumbnail"], "errors": [] },
  "tags": ["holiday"], "description": "..."
}
```

- `size`, `content_type`, `sha256`, `content`, `version`, `versions`, `created_at`, `modified_at`, `uploaded_at`, `uploaded_by`, `meta`, `extract`, `thumbnail` and `ai` (AI tags; see [AI](#ai)) are written only by HexDB. Document writes (PUT, PATCH, bulk, `_update`, transactions, GraphQL) keep their stored values whatever the request says.
- `name` and `path` can be changed with a PATCH: that renames or moves the file. A clash with another file's folder and name is a 409.
- Any other field (`tags`, `description`, your own) is yours.
- Files can't be created with `POST /media`; they're uploaded.

### Downloading

```bash
curl -O -J http://localhost:7700/media/01JZ.../content
curl http://localhost:7700/media/_files/2024/Iceland/IMG_0042.jpg -o IMG_0042.jpg
curl -H "Range: bytes=0-1023" http://localhost:7700/media/01JZ.../content
```

- `Range` (one range; several ranges get the whole file), `If-Range`, `ETag` (the SHA-256) with `If-None-Match` (304), `Last-Modified`, and `HEAD` work as browsers and media players expect, so audio and video can seek.
- `?version=N` reads an earlier version.
- `Content-Disposition` is `inline` for images (except SVG), audio, video, PDF and plain text, and `attachment` for everything else or with `?download=true`. With `X-Content-Type-Options: nosniff` and the API's `default-src 'none'` Content Security Policy, a stored HTML or SVG file can't run scripts in a browser.
- `GET /media/{id}/thumbnail` returns a file's thumbnail (404 if it has none).
- `GET /media/{id}` returns the document, as for any tessellation.

### Finding files

Searches run against the documents; content is read only when downloaded.

```bash
# By any field, including extracted metadata
curl -X POST http://localhost:7700/media/_query -H "Content-Type: application/json" \
  -d '{ "filter": { "meta.camera.model": "X-T5", "meta.taken_at": { "$gte": "2024-06-01" } }, "fields": ["name", "path", "meta.gps"] }'

# Every word of the query in the name, folders, tags, description or any metadata
curl -X POST http://localhost:7700/media/_query -d '{ "filter": { "$text": "glacier lagoon" } }' -H "Content-Type: application/json"

# One folder's files, and the folders under it
curl -X POST http://localhost:7700/media/_query -d '{ "filter": { "path": "/2024/" }, "sort": "name" }' -H "Content-Type: application/json"
curl -X POST http://localhost:7700/media/_aggregate -H "Content-Type: application/json" \
  -d '{ "filter": { "path": { "$startsWith": "/2024/" } }, "group_by": ["path"], "aggregates": { "files": { "$count": "*" }, "bytes": { "$sum": "size" } } }'

# SQL and GraphQL (dotted paths go in GraphQL variables, since literals can't contain dots)
curl -X POST http://localhost:7700/sql -d '{ "sql": "SELECT name, meta.title FROM media WHERE meta.artist = '\''Miles Davis'\''" }' -H "Content-Type: application/json"
```

Indexes on metadata fields (for example `meta.camera.model` or `meta.artist`) make such filters fast, as for any field.

**By meaning.** A [vector index](#vector-search) that embeds the extracted text finds files about something, whatever words they use. PDFs, office documents, text files and anything else with body text have it in `meta.text`. Extraction writes it after the upload, and that write queues the file for embedding, so a new file becomes searchable once both have run:

```bash
curl -X POST http://localhost:7700/tessellations/media/indexes -H "Content-Type: application/json"   -d '{ "kind": "vector", "fields": ["embedding"], "source": ["name", "description", "meta.title", "meta.text", "ai.description"] }'
curl -X POST http://localhost:7700/media/_query -H "Content-Type: application/json"   -d '{ "filter": { "path": { "$startsWith": "/contracts/" } }, "near": { "field": "embedding", "text": "termination notice period", "k": 5 }, "fields": ["name", "path"] }'
```

Images without text are found through what describes them: their name, tags, description, metadata and AI tags (`ai.description`). Their pixels aren't embedded.

### Metadata extraction

After each upload, new version or version restore, the Overseer reads the file in the background: `extract.status` is `pending` until `meta` (and `thumbnail`) are written, then `done`, with the extractors that found something and any errors. A file that can't be read is still stored and searchable by name, folder, type, size, hash and dates. `POST /media/_reextract` (or `?id=` for one file) reads files again. Files that are pending, or were read by an older version of the extractors, are queued again when a hex becomes the Overseer.

**Common fields.** The first source that has a value wins; format-specific tags are read before XMP:

| Field | From |
| --- | --- |
| `title`, `description`, `subject`, `author`, `keywords`, `copyright`, `language`, `publisher`, `creator_tool`, `rating` | Any family below |
| `artist`, `album`, `album_artist`, `composer`, `genre`, `year`, `track`, `disc`, `comment`, `label`, `isrc`, `bpm` | Audio and video tags |
| `taken_at`, `recorded_at` | EXIF, IPTC, XMP, QuickTime, Broadcast WAV |
| `duration_ms`, `bitrate_kbps`, `sample_rate`, `channels`, `bit_depth`, `codec` | Audio and video streams |
| `width`, `height`, `orientation`, `color_mode`, `layers` | Images, video, Photoshop, DICOM |
| `color_profile` | The embedded ICC profile's description ("sRGB IEC61966-2.1", "Display P3", ...) |
| `camera` (`make`, `model`, `lens`, `serial`), `exposure` (`f_number`, `exposure_time`, `focal_length`, `iso`, ...) | EXIF, XMP, QuickTime, GoPro telemetry, DICOM |
| `gps` (`lat`, `lon`, `alt`), `location` (`city`, `state`, `country`, `sublocation`) | EXIF, QuickTime, GoPro telemetry (the first fix), IPTC, XMP |
| `pages`, `words`, `lines`, `slides` | PDF, Office, OpenDocument, text |
| `text` | The start of the file's text (plain text, Markdown, PDF, Word, PowerPoint, Excel, OpenDocument, SVG, archive listings), for `$text` |

**Tag families.** Each is kept under its own key in `meta`:

| Key | Read from |
| --- | --- |
| `exif` (with `GPS`) | JPEG, TIFF, HEIC/HEIF, AVIF, PNG, WebP, and camera RAW (CR2, CR3, NEF, ARW, DNG, RAF, ORF, RW2, PEF, ...) |
| `iptc` | IPTC-IIM in JPEG (Photoshop APP13), PSD, TIFF |
| `xmp` | Any file with an XMP packet: JPEG, TIFF, PNG, PSD, AI, PDF, MP4, InDesign, SVG (RDF) and more |
| `png` | PNG `tEXt`, `zTXt` and `iTXt` chunks |
| `psd` | Photoshop documents (PSD, PSB): size, channels, depth, color mode, layers, writer |
| `image` | Image format and dimensions (most formats) |
| `id3v1`, `id3v2`, `ape`, `vorbis`, `mp4`, `riff_info`, `aiff` | MP3, AAC, FLAC, Ogg Vorbis/Opus/Speex, M4A/MP4, WAV, AIFF, APE, WavPack, Musepack |
| `bext`, `ixml` | Broadcast WAV (BWF) description, originator, time reference, loudness, coding history; iXML from field recorders (project, scene, take, notes, track names) |
| `asf` | WMA and WMV |
| `quicktime` | MOV, MP4, 3GP and Matroska/WebM track metadata (make, model, creation date, duration, size, ISO 6709 location) |
| `matroska` | MKV and WebM Info, Tracks and Tags |
| `mpeg7` | MPEG-7 descriptions (titles, people, keywords, annotations, genres), in XML files or embedded |
| `pdf` | PDF and Illustrator (AI) Info dictionaries and page counts, and `text_pages`, the pages that had text (files up to 64 MB). Body text goes to `text`, page by page; PDFs that need a password and scanned pages (images of text) have none |
| `icc` | Embedded ICC color profiles in JPEG, PNG, WebP, TIFF, PSD, HEIC and AVIF: description, copyright, manufacturer, model, version, device class, color space, connection space, rendering intent, creation date |
| `gpmf` | GoPro telemetry in MP4: the camera (`device`), the sensors it logged (accelerometer, gyroscope, GPS, ...), and from GPS (GPS5, or GPS9 on HERO11 and later) `gps` with the fix count, start and end times, distance, top speed, altitude range and a `track` of up to 500 `[lat, lon, alt]` points |
| `eps` | EPS/PostScript DSC comments |
| `office`, `odf`, `epub` | Word, Excel and PowerPoint properties; OpenDocument meta; EPUB package metadata |
| `font` | TrueType and OpenType name tables |
| `svg` | SVG size, title and description |
| `dicom` | Non-identifying DICOM tags (modality, study and series description, manufacturer, size). Patient names and IDs are never read |
| `archive` | ZIP, JAR, APK, TAR and `.tar.gz` entry names and counts |
| `c2pa` | Whether a file carries C2PA content credentials, and its claim generator |

**Limits.** Extraction reads at most `files.extract_max_mb` (64) of a file and stops after `files.extract_timeout_seconds` (30). Each extractor runs on its own: one that fails or panics adds a line to `extract.errors` and the others still run. Strings are cut at 4,096 bytes, arrays and objects at 500 items; `meta.text` is at most `files.text_kb` (64) KB. A `meta` larger than 256 KB loses its largest tag families first (listed in `meta.dropped`). Binary data (embedded thumbnails, maker notes, cover art) is left out.

**The parser sandbox.** Files come from users, and file parsers are where a hostile file does harm, so extraction, thumbnails and video frames are made in a separate worker process (`files.sandbox`, on by default): the server's own executable, started for one file at a time. The worker never sees the store, the keys or the network. It asks the hex for byte ranges of the file over a pipe, and the hex reads them from the encrypted store, enforcing the read budget and deadline itself. The worker gets an empty environment and no handles but its pipes, and is killed at the deadline or if the hex exits. On Linux it also runs under resource limits (`files.sandbox_memory_mb`, 1024, of memory, CPU seconds, no file writes, few descriptors) and a seccomp filter that allows only memory, thread, clock and pipe system calls: opening files, sockets and starting programs fail. On macOS the resource limits apply (macOS doesn't enforce the memory one). On Windows (since 2.5) the worker runs in the `HexDB.Parser` AppContainer, which can read only the worker's executable and has no network. It also runs in a job object with a memory limit, a CPU-time limit, no child processes and UI restrictions. `/status` shows `storage.files.parser_sandbox` (runs, failures, workers stopped at the deadline). Turning the sandbox off parses files in the server process, as before 2.0.

Text in images and scanned PDFs is read with OCR when Tesseract is installed (see [OCR and outside tools](#ocr-and-outside-tools)); the AI can also read them (see [AI](#ai)).

Extractor version 3 (2.0) added PDF body text, ICC profiles and GoPro telemetry: files read by an older version are read again when a hex becomes the Overseer. AI results are kept, since the content hasn't changed.

### Thumbnails

Images that the server can decode (JPEG, PNG, GIF, WebP, BMP, TIFF), Photoshop files (their embedded preview), SVG drawings (drawn with resvg; only images embedded in the file as `data:` URLs are drawn, a link to a file or URL never is), PDFs (their first page, rendered with hayro) and RAW camera files (CR2, CR3, NEF, ARW, DNG, RAF, ORF, RW2, PEF, SRW and others, known by their extension: the JPEG preview the camera stored) get a thumbnail during extraction: at most `files.thumbnail_px` (320) on the longest side, never enlarged, with EXIF orientation applied; JPEG, or PNG when the image has transparency. Turn them off with `files.thumbnails = false`.

So do H.264 videos in MP4, MOV, M4V and 3GP files, uploaded any way (API, CLI, drivers or the admin UI). HexDB reads the file's index, picks the keyframe about a third of the way in, past intros and fades from black, and decodes only that frame, within the same read budget and deadline as extraction; the video's rotation is applied. Fragmented MP4 (browser recordings, DASH) uses its first frame. The decoder is Cisco's OpenH264, built into the binary (see THIRD-PARTY-NOTICES.md). HEVC, VP9 and AV1 video, other containers (WebM, Matroska, AVI, MPEG-TS and more) and HEIC and AVIF photos get thumbnails from ffmpeg when it's installed (see [OCR and outside tools](#ocr-and-outside-tools)); without it, the admin UI shows a frame the browser decodes instead. Building with `cargo build --no-default-features` leaves the decoder out. Files read by an older version of the extractors, including videos uploaded before this, are read again when a hex becomes the Overseer.

#### Missing thumbnails

Every hex that keeps a file keeps its thumbnail. If the Overseer finds one it doesn't have, it copies it from another hex, or makes it again from the file when no hex has it. It checks every 10 minutes, and on `POST /scrub`. Copying and making many thumbnails takes longer than the check itself: files are read one at a time.

A lattice backup (and shipping for point-in-time restore) is refused with 503 while content or a thumbnail is missing; `POST /backup?scope=hex` still runs, and answers `complete: false` with `missing_file_chunks`.

With `files.extract = false` HexDB doesn't read files, so it doesn't make thumbnails again. A thumbnail no hex has then stays missing, and backups wait, until you act:

1. Start every hex that may still have it, and send `POST /scrub` to the Overseer (on a split lattice, to each partition's). `thumbnails_missing: 0` means backups can go on.
2. If a thumbnail is lost for good, send `POST /scrub?drop_lost_thumbnails=true` to the Overseer (needs `maintenance`; audited). It takes the thumbnails no hex has off their files, without reading the files; the files, their metadata and their versions stay. It leaves a thumbnail alone while a hex it knows is unreachable. HexDB forgets a hex that has been away for about 5 minutes, so check that they're all up first.

Those files then wait for extraction, like files uploaded with it off: turn `files.extract` on and their thumbnails are made when the Overseer starts.

### OCR and outside tools

Two programs HexDB uses when they're installed, for what it doesn't do itself. The Docker image includes both (and HexDB Enterprise lattices run that image); elsewhere, install them and HexDB finds them at startup.

| Program | For | Setting |
|---|---|---|
| [Tesseract](https://github.com/tesseract-ocr/tesseract) | OCR: the text of images and scanned PDFs | `files.tesseract` |
| [ffmpeg](https://ffmpeg.org) | Thumbnails of HEIC and AVIF photos, HEVC, VP9 and AV1 video, and WebM, Matroska, AVI, MPEG-TS, MPEG-PS, FLV, Ogg and ASF/WMV files | `files.ffmpeg` |

Each setting is `auto` (the default: the PATH, then the usual install folders, such as `C:\Program Files\Tesseract-OCR` on Windows and `/opt/homebrew/bin` on macOS), a path to the program, or `off`. HexDB asks each for its version at startup; `/status` lists what it found under `storage.files.tools`, and the log says `Using tesseract (...) at ...`.

**OCR.** After a file's metadata is extracted, Tesseract reads:
- images (JPEG, PNG, TIFF, BMP, GIF, WebP) up to 64 MB;
- PDFs with less than 200 characters of text of their own (scans), up to `files.ocr_pages` pages (20), each rendered at about 200 dpi by the parser.

The text goes in `meta.text`, so it's found by `$text` searches like any extracted text, up to `files.text_kb`. `meta.ocr` says how: `{"engine": "tesseract", "version", "languages", "pages", "chars"}`. Text that doesn't read like words (at least three words of three letters or more) isn't kept, so photos with no writing in them don't fill the index with stray marks. `files.ocr_languages` names Tesseract's languages, joined with `+` (`eng`, the default; `eng+deu` for English and German); each needs its traineddata installed (`apt install tesseract-ocr-deu`, for example). Files extracted before 2.5 are read again (extraction version 4).

**ffmpeg thumbnails.** For HEIC photos and MP4/QuickTime video in HEVC, AV1 or VP9, HexDB's parser reads the file's index and hands ffmpeg only what it needs: the photo's tiles (phones store a photo as a grid of tiles, which ffmpeg puts back together) or one keyframe about a third of the way in, turned upright. Other video formats send ffmpeg their first 32 MB. The thumbnail follows `files.thumbnail_px`, as for images.

**Isolation.** The file itself is stored as always (encrypted, versioned, replicated); the programs only read it. Neither ever gets a copy on disk: HexDB writes what it should read to its standard input and reads the result from its standard output, so the decrypted content they work on stays in memory. Each runs in the [process sandbox](#isolation) plugins use: no network, no folder it can write, HexDB's data, configuration and TLS key kept out, 1.5 GB of memory, a CPU-time limit, one process, a clean environment (`PATH` and `TESSDATA_PREFIX` pass through), and a 60-second deadline per page or thumbnail.

**The image's ffmpeg** is a small build (about 8 MB, `docker/build-ffmpeg.sh`) with only the decoders, containers and filters above, from Debian's own source package; the full `ffmpeg` package would add over 500 MB of libraries HexDB doesn't use. The image carries Tesseract with English.

### Versions

Uploading to a path that has a file makes a new version. The previous one moves to `versions` (newest first), up to `files.max_versions` (10) and, with `files.version_days` set, no older than that. Versions share unchanged chunks, so a small edit to a large file stores little.

```bash
curl http://localhost:7700/media/01JZ.../versions                      # {"current", "versions"}
curl -O -J "http://localhost:7700/media/01JZ.../content?version=1"
curl -X POST http://localhost:7700/media/01JZ.../versions/1/restore    # version 1's content becomes the next version
```

A restore makes a new version (with `restored_from`), so the version it replaced is kept and the rollback can itself be undone.

### Trash

Deleting a file's document (`DELETE /media/{id}`, or a delete in a transaction or GraphQL) moves it to the trash, with `from`, `trashed_at`, `trashed_by` and an expiry `files.trash_days` (30) later. Expired files are gone for good.

| Request | Does |
| --- | --- |
| `GET /media/_trash` | Trashed files from `media`: `{"documents", "total"}` |
| `POST /media/_trash/{id}/restore` | Puts the file back. If its folder and name are taken: 409; add `?name=` or `?path=` |
| `DELETE /media/_trash/{id}` | Deletes it for good |
| `DELETE /media/_trash` | Empties the trash |

Dropping a files tessellation drops its trashed files too.

**Folders.** `DELETE /media/_folders/{folder}` moves the files directly in a folder to the trash, and with `?recursive=true` everything below it too, as one [delete batch](#the-trash-and-the-delete-history) that restores in one step. `?dry_run=true` previews it and `?expect=N` guards it, as for `_delete`; the root folder (`DELETE /media/_folders?recursive=true`) also needs `all=true`. It needs `delete`.

A file can belong to a document through a [parent link](#parent-links-and-cascading-deletes) on one of its own fields, and is then trashed and restored with that document.

### Malware scanning

Every uploaded file is scanned before it's stored (`files.scan`, on by default), on the Overseer, which takes every upload. The scan runs after the file's chunks are on disk and before its document commits, so a file that doesn't pass never becomes a document in its tessellation and never reaches another hex.

**Engines.** Both are free and need no account.
- **ClamAV**, reached through its daemon, `clamd`, over TCP or a Unix socket. HexDB never links ClamAV's library, so the daemon's GPL licence stays with it. The daemon holds its signatures in memory and updates them several times a day.
- **YARA-X**, built into HexDB (VirusTotal's Rust implementation of YARA rules), with HexDB's own rules always loaded (starting with the EICAR test file) and any rules you add in `files.scan.yara_rules` (a directory of `.yar` and `.yara` files, searched recursively). 32-bit builds leave YARA-X out.

**More YARA rules.** HexDB doesn't ship third-party rules: community sets keep their authors' licences, which include share-alike and non-commercial terms, so each installation downloads them for itself. [YARA Forge](https://github.com/YARAHQ/yara-forge) collects vetted rules from many sources each week; its core package (about 5,000 rules) compiles with YARA-X:

```bash
curl -L -o core.zip https://github.com/YARAHQ/yara-forge/releases/latest/download/yara-forge-rules-core.zip
unzip -o core.zip -d /var/lib/hexdb-yara        # then files.scan.yara_rules = "/var/lib/hexdb-yara"
```

Rules are compiled when HexDB starts (a few seconds for the core package), so restart the hexes after updating them; changed rules then rescan stored files (below). A rule file that doesn't compile is left out and named in the warning, rather than stopping HexDB. Each rule's `license` and `author` are in its `meta` section.

**Results.** A clean file records the verdict on its document as `scan`: `status` (`clean`), the `engines` that scanned it with their versions (ClamAV's includes its signature version), and `scanned_at`. A file over `files.scan.max_size_mb` (2000) isn't sent to ClamAV, and one over `files.scan.yara_max_mb` (128) skips YARA-X, which reads the whole file into memory; such a file is stored with `status` `not_scanned` and `skipped` saying why, never as clean.

**Quarantine.** A file either engine flags isn't stored. The upload answers 422 `file_quarantined`, naming what matched, and the file is kept in quarantine instead: on the Overseer only, never replicated, never downloadable. Administrators review it on the Quarantine page or with:

| Endpoint | |
| --- | --- |
| `GET /quarantine` | Quarantined files, newest first: tessellation, path, name, size, uploader and `scan` with its `detections` |
| `POST /quarantine/{id}/release` | A false positive: store it in its tessellation as a normal file (or a new version), recorded as `scan.released_by` |
| `DELETE /quarantine/{id}` | Delete it for good; its content goes with the next garbage collection |
| `POST /quarantine/test-scanner` | Whether a ClamAV answers at `{"address"}`, before saving it: `{"ok", "version"}` or `{"ok": false, "error"}` |
| `POST /quarantine/rescan` | Scan every stored file again now (202), for example after adding YARA rules |

Quarantining, releasing and deleting are audited (`file.quarantined`, `file.released`, `file.quarantine_deleted`). Asked on a replica, these requests are passed to the Overseer. Quarantine stays with the hex that scanned the file: after a failover, the files quarantined on the old Overseer are on that hex, not the new one.

**Rescans.** A file that was clean when it was stored may match a signature published later. When ClamAV's signatures or the YARA rules change, the Overseer scans every stored file's current version again, at most once every `files.scan.rescan_hours` (24; 0: never), one file at a time in the background; files stored before scanning was on get scanned this way too. A file it flags moves to quarantine: its document leaves its tessellation (so every hex drops it) and the quarantine keeps it, marked `rescan`. Clean files aren't rewritten. `/status` shows the passes (`storage.scan.rescan`: `running`, `scanned`, `found`, `finished_at`, and what they scanned with); a pass the scanner interrupts resumes where it stopped. Earlier versions of a file aren't rescanned.

**When the scanner can't answer.** If ClamAV is configured (or was found, below) but can't answer, an upload answers 503 `scanner_unavailable` with `Retry-After` and nothing is stored: no file enters the lattice unscanned. This is also the case for a minute or two after ClamAV starts, while it loads its signatures.

**Without ClamAV.** `files.scan.clamd` is `auto` by default: at startup HexDB looks for a ClamAV on its own machine (`127.0.0.1:3310` and the usual Unix sockets). If there's none, uploads are scanned by YARA-X's rules alone, which catch far less, and HexDB says so in its startup log, in `/status` (`storage.scan.warning`) and on the dashboard. `files.scan.enabled = false` turns scanning off on a hex (also said loudly).

**Turning it off and on.** An administrator can turn scanning off for the whole lattice, and back on, under Settings, Files and malware scanning (the lattice setting `files.scanning`, which takes effect at once, without a restart). While it's off, uploads are stored unscanned, stored files aren't rescanned, and the dashboard says so. Files stored while it was off are scanned by the next rescan after it's back on, once the signatures change, or at once with `POST /quarantine/rescan`.

**Turning uploads off.** `files.uploads = false` on a hex refuses new uploads (403) while files already stored can still be read, moved and deleted; a host whose plan has no scanner uses it.

**Setting up ClamAV.**
1. Install it: `sudo apt install clamav-daemon clamav-freshclam` (Debian, Ubuntu), `brew install clamav` (macOS), the installer from clamav.net (Windows), or a container image: `ghcr.io/dreaminhex/hexdb-clamav:1.5` (linux/amd64 only), the official `clamav/clamav` image with Alpine's current packages. The official image can go weeks without Alpine's security fixes; HexDB's is rebuilt weekly, and one with a High or Critical flaw that has a fix isn't published. The Docker Compose file builds and runs it for the lattice already ([deploy/clamav/Dockerfile](deploy/clamav/Dockerfile); `docker compose build --pull --no-cache clamav` picks up later fixes); the Helm chart runs it when `clamav.enabled` is true.
2. Let `freshclam` keep the signatures current; the packages and the image run it. ClamAV's download servers limit how often a host may update, and expect a private mirror (`cvdupdate`) for more than about ten hosts, so run one ClamAV per lattice, not one per hex.
3. Raise clamd's limits to HexDB's: by default clamd refuses streams over 25 MB and checks only the first 100 MB of a file, answering "clean" for the rest. [deploy/clamav/clamd.conf](deploy/clamav/clamd.conf) sets `StreamMaxLength` and `MaxFileSize` to 2000M and `AlertExceedsMax`, so a file clamd couldn't fully check is reported rather than passed. Use it as `/etc/clamav/clamd.conf` (the image) or merge it into your `clamd.conf`.
4. Point HexDB at it. On the same machine, `auto` finds it. Elsewhere, open **Settings, Files and malware scanning** in the admin UI, enter its address (`scanner.internal`, or `scanner.internal:3310`) under ClamAV address, press Test, then Save. Every hex uses it at once, without a restart. The command line does the same: `hexdb config set files.clamav_address scanner.internal:3310`. Update every hex to a version that has this setting before you save it: an older hex refuses a configuration with a setting it doesn't know, and keeps its previous one. To set it in the config file instead, give every hex the same address, since any hex can become the Overseer; the shared setting, when there is one, wins:

   ```toml
   [files.scan]
   clamd = "tcp://scanner.internal:3310"   # or HEXDB_FILES__SCAN__CLAMD
   ```
5. Check it: Settings, `/status` and the dashboard show ClamAV's version and signature date, and uploading the [EICAR test file](https://www.eicar.org/download-anti-malware-testfile/) (harmless, flagged by every scanner) puts it in quarantine.

ClamAV needs 3-4 GB of memory: its engine takes about 1.2 GB, and twice that briefly while it loads new signatures. `ConcurrentDatabaseReload no` in `clamd.conf` keeps it near 1.3 GB, at the cost of about a minute's pause in scanning (uploads are held) while it reloads. The connection to clamd isn't encrypted, so keep it on a private network.

### File approvals

A files tessellation can hold every upload for review before it goes live, like a pull request. Approvals are off by default and are turned on per files tessellation. Administrators set them under Settings, Files and malware scanning, or with `PUT /approvals/rules`:

```json
{
  "default": { "reviewers": ["ana@example.com", "raj@example.com", "lee@example.com"], "required": 2 },
  "tessellations": {
    "media": { "enabled": true },
    "contracts": { "enabled": true, "reviewers": ["legal@example.com", "cfo@example.com"], "required": 1 }
  }
}
```

A tessellation uses the default's reviewers and count unless it sets its own. Reviewers are given by email address and must be users of the lattice; other addresses are refused. An enabled tessellation needs at least `required` reviewers.

**Submissions.** With approvals on, every upload to the tessellation is a submission: a new file, or a new version of one. This covers PUTs, resumable uploads, the CLI, drivers, the admin UI and quarantine releases, and administrators' and reviewers' uploads too; nobody skips review. The content is stored, scanned and replicated as usual and is durable when the upload answers, but the tessellation doesn't change. The upload answers `202 Accepted` with the submission (`Location: /approvals/<id>`). Until it goes live, the file can't be found, queried, linked, shared or downloaded through the tessellation (REST, SQL, GraphQL, MCP, A2A, the change feed, thumbnails). Only its uploader, its reviewers and administrators can see the submission and its content. Files stored before approvals were turned on stay live.

**Going live.** A submission goes live when it has `required` approvals from its reviewers and no open thread. The uploader's own approval never counts. The file, or its new version, commits in the same write as the submission's change to `approved`, as the uploader: their role, quota and `uploaded_by`, as if they had uploaded it then. An uploader who has since been removed or locked can't publish, and the submission says so. One decline declines the submission; a fix is a new upload. The uploader or an administrator can withdraw a pending submission. Declined and withdrawn submissions, and their content, are kept for `files.trash_days`, then removed. If a submission can't reach its count (too few reviewers besides its uploader), an administrator replaces its reviewers.

**Threads.** The uploader, the reviewers and administrators can start comment threads on a submission and reply to them. A thread's author, the uploader or a reviewer can resolve or reopen it. Every thread must be resolved before the submission goes live: the approval that completes the count is recorded, and resolving the last open thread publishes the file.

**Rollback.** An administrator, or a reviewer of an approved submission, can roll it back while its version is still the file's current one. A new version is undone by restoring the version before it, as a new version; a new file goes to the trash. Both are live at once. Earlier versions were all live once, so restoring a version directly needs no approval.

**Notifications.** With outbound email set up (`email.*`), reviewers are emailed when a file is submitted, the uploader when it is approved, declined or rolled back, and the other participants when someone comments. Addresses on domains reserved never to deliver (`example.com`, `.example`, `.test`, `.invalid`, `.local`, `localhost`) are skipped, so demo and test users are never mailed. Each email has a button straight to the submission on the Approvals page (`/ui/reviews?id=...`) when `email.link_url` is set to the lattice's public address (e.g. `hexdb config set email.link_url https://hexdb.example.com`; when it isn't, `oauth.resource`, then the hex's own `network.public_url` in `hexdb.toml` or `HEXDB_NETWORK__PUBLIC_URL`, which HexDB Enterprise sets to the lattice's address); without either, it says to open Files, Approvals. The Approvals page lists submissions either way, and the header's bell shows how many are waiting.

**Quotas.** A submission is checked against its uploader's quota when it is submitted, counting their other pending uploads, so pending uploads can't pile up past it. It is charged only when it goes live.

**Turning approvals off** affects later uploads only. Pending submissions stay pending and can still be decided; the admin UI says how many before it turns a tessellation's approvals off. Deleting a files tessellation drops its submissions. Decisions, comments and rollbacks stay in the audit trail (`file.submitted`, `file.approved`, `file.declined`, `file.published`, `file.withdrawn`, `file.comment`, `file.thread_resolved`, `file.rolled_back`, `files.approval_rules`).

```bash
curl http://localhost:7700/approvals?waiting=true -H "Authorization: Bearer $KEY"     # waiting for your decision (?status=, ?tessellation=)
curl http://localhost:7700/approvals/01J... -H "Authorization: Bearer $KEY"           # one submission, with its decisions and threads
curl -o review.pdf http://localhost:7700/approvals/01J.../content -H "Authorization: Bearer $KEY"
curl -X POST http://localhost:7700/approvals/01J.../approve -H "Authorization: Bearer $KEY" -d '{ "note": "Looks right" }'
curl -X POST http://localhost:7700/approvals/01J.../decline -H "Authorization: Bearer $KEY" -d '{ "note": "Wrong logo" }'
curl -X POST http://localhost:7700/approvals/01J.../comments -H "Authorization: Bearer $KEY" -d '{ "body": "Is page 3 final?" }'   # "thread": "<id>" to reply
curl -X POST http://localhost:7700/approvals/01J.../threads/01J.../resolve -H "Authorization: Bearer $KEY"                  # or /reopen
curl -X POST http://localhost:7700/approvals/01J.../withdraw -H "Authorization: Bearer $KEY"
curl -X PUT  http://localhost:7700/approvals/01J.../reviewers -H "Authorization: Bearer $KEY" -d '{ "reviewers": ["ana@example.com"] }'
curl -X POST http://localhost:7700/approvals/01J.../rollback -H "Authorization: Bearer $KEY"
```

**In a lattice.** Submissions are kept in `_approvals`, a replicated system tessellation, and their content is replicated, garbage-collected, backed up and restored like the trash's. Requests sent to a replica go to the Overseer. On a partitioned lattice a submission is in its file's partition (a new file's ID is reserved when it's submitted), so it moves with its slice and commits with its file in one partition. Requests about a submission go to its partition, the rules are partition 0's, and the list merges every partition's.

### Upload quotas

Administrators can limit how much each user keeps in files: `quotas.default_mb` and `quotas.default_files` in the lattice configuration apply to every user without their own limit (0: no limit; administrators get only a limit of their own), and a user's `quota_mb` and `quota_files` (the Users page, or `PATCH /users/<login>`; `null` returns them to the default, 0 means no limit) override it. A user's usage is what their uploads keep stored: every file whose current version they uploaded, in any files tessellation and in the trash, with its earlier versions. An upload that would go past a limit is refused with 507 `quota_exceeded`: before it starts when its size is known (a resumable upload's `size`, a PUT's `Content-Length`), and again when it's committed. Uploads committing at the same time can't share the room left: each holds its size from that check until it's stored. A new version counts its bytes but isn't a new file. Moving files to the trash doesn't free room; purging them does. `GET /auth/quota` shows your limits and usage, and the Files page shows a bar when a limit applies.

A files tessellation can have limits of its own, whoever uploads: `PUT /tessellations/media/quota` with `{"mb": 5000, "files": 100000}` (either may be left out; `null` removes them; needs `manage`). They count everything the tessellation holds, earlier versions and its trashed files included, and an upload past one is refused with 507 `quota_exceeded`, administrators' too. `GET /tessellations/media` shows the `quota` and `quota_used`. With file approvals on for it, it also shows `approvals`: `{"enabled": true, "required": 2, "reviewers": 2}`. Counting a user's usage is an index lookup: each files tessellation gets an index on `uploaded_by` the first time a quota is counted.

### Sharing links

A sharing link gives people without an account one file, or the files under one folder: `https://<hex>/_s/<code>`. A browser opening it gets a page with a preview and a Download button (and the folder's files, for a folder link); scripts get JSON. Users with the `share` permission make links on the Files page (Share, or Share folder) or with the API, and see them under Shared links, with their downloads, where they can copy or delete them. Administrators can see everyone's.

```bash
curl -X POST http://localhost:7700/shares -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
  -d '{ "tessellation": "media", "file_id": "01J...", "expires_in_days": 7, "password": "a long passphrase", "max_downloads": 10, "note": "for the press" }'
# -> { "code": "PVETfyjH", "path": "/_s/PVETfyjH", ... }   ("folder": "/art/" instead of file_id for a folder)
curl http://localhost:7700/_s/PVETfyjH                      # what the link is (no account needed)
curl -X POST http://localhost:7700/_s/PVETfyjH/unlock -d '{ "password": "..." }'   # -> { "token" }, valid for an hour
curl -o cover.png "http://localhost:7700/_s/PVETfyjH/content?download=true"         # &t=<token>; &file=<id> in a folder link
curl http://localhost:7700/_s/<code>/files                  # a folder link's files
curl -X DELETE http://localhost:7700/shares/PVETfyjH -H "Authorization: Bearer $KEY"
```

**Codes: MAR-62.** Link codes are made with MAR-62, an algorithm by HexDB's author first used for the gotoit.us link shortener: an HMAC-SHA256 over the time (in nanoseconds), a random nonce and what is linked (the tessellation and the file or folder), whose first 47 bits are written in Base62 (0-9, A-Z, a-z) and padded to 8 characters. The HMAC key is derived from the lattice key, so codes can't be predicted without it, and every hex resolves every link. A code is also its link's document ID in the `_shares` system tessellation (the 47-bit value), so a lookup is one read; a code already in use is drawn again with a new nonce.

**What a link can reach.** Only what it names: one file, or the files under one folder, as its maker sees them. A link acts as its maker, resolved on every request, so their read grant, row filters and folder limits apply, and the link stops working when they lose the `share` permission or access to the tessellation, or their account is locked or removed.

**Limits.** Links expire: `sharing.default_days` (7) unless the maker says otherwise, at most `sharing.max_days` (30; 0 lets links never expire). A link can need a password (stored as an Argon2 hash; `sharing.require_password` makes it mandatory), and allow a number of downloads (a download is a `GET` of the content from its start; a thumbnail isn't one). `sharing.enabled` turns links off everywhere.

**Guessing and leaking.** Unknown, expired, used-up and deleted codes all answer the same 404, and they and wrong passwords count toward a lockout per client address (the sign-in limits), so codes can't be found by trying them. Responses carry `X-Robots-Tag: noindex`, `Referrer-Policy: no-referrer` (the code never leaves in a `Referer`), `nosniff` and the download CSP; HTML and SVG are always downloads. Each link's creation, downloads (with the client address), wrong passwords and deletion are audited (`share.create`, `share.download`, `share.unlock`, `share.delete`). Anyone who has a link can pass it on, so prefer passwords and short expiries for anything sensitive.

### How file content is stored

1. **Chunks.** A file is cut into content-defined chunks (FastCDC: 512 KB to 8 MB, 2 MB on average), so an edit changes only the chunks around it. A chunk's ID is a keyed BLAKE3 hash of its content, keyed with a random content key kept in the catalog, so identical content is stored once across all files, versions and tessellations, while the ID doesn't reveal a known file's plain hash.
2. **Compression.** Images, audio and video, lossless or not (WAV, AIFF, FLAC, TIFF, RAW, PSD, JPEG, MP3, MP4, ...), and already-compressed formats (ZIP, gzip, 7z, Office files, EPUB, ...) are stored byte for byte. Other chunks are compressed with Zstandard when that saves at least 5%. Zstandard is lossless either way.
3. **Encryption.** Each chunk is encrypted with AES-256-GCM under the storage key, with its ID as authenticated data.
4. **Vertices.** The encrypted chunk is split with the hex's Reed-Solomon code into four data and two parity fragments, and fragment *n* is appended to vertex *n*'s pack file, with a BLAKE3 hash. Any two vertices can lose or corrupt a chunk's fragments and it's still read: the missing fragments are rebuilt and written back. `files.vertex_paths` puts the six vertices in six directories, for example on six disks, so a chunk survives losing any two of them.
5. **Durability.** A file's chunks are written and fsynced before its document commits, so every file in the index has its content. A crash mid-upload leaves unreferenced chunks, which garbage collection removes.
6. **Manifest.** A file's chunk list is itself stored as a chunk, referenced by `content.manifest`.

**Garbage collection** runs with each compaction (`storage.compaction_frequency`, or `POST /compact`, whose answer includes `chunks`): chunks no file, version, trashed file or upload session references are removed, packs that are mostly dead are rewritten, and chunks still under a previous storage key are re-encrypted. Chunks of uploads in progress are kept.

**Scrubbing** verifies every fragment every `files.scrub_hours` (24), or on `POST /scrub` (needs `maintenance`), and rewrites bad ones. A chunk that can't be rebuilt from this hex's vertices is copied from another hex. On the Overseer it also looks for missing thumbnails (see [Missing thumbnails](#missing-thumbnails)): the answer's `thumbnails_copied`, `thumbnails_queued`, `thumbnails_dropped` and `thumbnails_missing` say what it did.

**Memory.** The chunk index takes about 80 MB per TB stored. Recently read chunks are cached in `files.cache_mb` (64). File content counts against `storage.disk_mb`: with parity, about 1.5 times the (compressed) content.

`/status` reports `storage.files`: chunks, content and stored bytes, pack files, degraded chunks, chunks on old keys, chunks copied from other hexes, and per-vertex bytes, corrupt fragments found and repairs.

### Files in a lattice

- Replicas create files tessellations as files tessellations, and use the Overseer's content key (sent sealed with the lattice transfer key) so a chunk has the same ID on every hex.
- As file documents arrive, a replica copies the chunks it's missing from the Overseer (four at a time), and checks every file after a full sync and every 10 minutes.
- A read of content a replica doesn't have yet (or can't rebuild) is fetched from another hex and kept.
- Chunks travel sealed with AES-256-GCM under a key derived from the lattice key, bound to their ID, so they stay secret without TLS. `GET /lattice/chunks/{id}` needs a lattice signature and is served by every hex, so hexes repair each other.
- Uploads and resumable parts sent to a replica are streamed to the Overseer. Metadata extraction runs on the Overseer; replicas receive the results.
- A sliced replica passes downloads on from the Overseer as they arrive, ranges included and with their `Content-Length`, so a large file isn't held in its memory first.

### Command line

```bash
export HEXDB_TOKEN=hxk_...
hexdb put media IMG_0042.jpg IMG_0043.jpg --to /2024/Iceland   # files of 16 MB and more go in resumable parts
hexdb put media ./Pictures -r --to /photos                     # a folder, keeping its structure
hexdb ls media /2024                                           # subfolders and files
hexdb ls media --search "glacier lagoon"
hexdb get media 2024/Iceland/IMG_0042.jpg -o ~/Downloads       # by path or ID; --version N for an earlier one
hexdb rm media /2024/Iceland -r                                # a folder and everything below it; shows what would go and asks
```

## 17. Functions, schedules and triggers

A function is saved on the server and run by name with parameters.

| Kind | Body |
| --- | --- |
| `query` | A filtered, sorted query on `tessellation` (the `_query` body) |
| `aggregate` | An aggregation on `tessellation` (the `_aggregate` body) |
| `transaction` | `{"operations": [...]}` across tessellations, atomic |
| `script` | `code` in Python, TypeScript or JavaScript, run in a separate process |

```bash
curl -X POST http://localhost:7700/functions -H "Content-Type: application/json" -d '{
  "name": "orders_by_status",
  "kind": "query",
  "tessellation": "orders",
  "description": "Recent orders with a status",
  "params": [{ "name": "status", "type": "string", "required": true },
             { "name": "limit", "type": "integer", "default": 50 }],
  "body": { "filter": { "status": { "$param": "status" } }, "sort": "-created", "limit": { "$param": "limit" } }
}'

curl -X POST http://localhost:7700/functions/orders_by_status/run -H "Content-Type: application/json" \
  -d '{ "params": { "status": "paid" } }'
# => { "result": { "documents": [...], "total": 12 }, "ms": 3 }
```

**Parameters** are declared with:
- `name`;
- `type`: `string`, `number`, `integer`, `boolean`, `object`, `array` or `any`;
- `required`, `default` and `description`.

The body references a parameter as `{"$param": "name"}`, anywhere in the JSON. HexDB checks the types, fills in defaults, and substitutes the values. Values are never interpolated into text, so there's nothing to inject.

**Permissions.** A function always runs with the permissions of whoever runs it: a query needs read access to its tessellation, a transaction whatever its operations need. Anyone signed in can run a function and see its name, description and parameters; only administrators see its query, operations or script code, and only they create, change or delete functions, because scripts run code on the server.

### Scripts

```json
{
  "name": "order_count",
  "kind": "script",
  "runtime": "python",
  "timeout_seconds": 30,
  "params": [{ "name": "tessellation", "type": "string", "default": "orders" }],
  "code": "import json, os, sys, urllib.request\nparams = json.load(sys.stdin)[\"params\"]\n..."
}
```

**Input.** A script reads `{"params", "function", "caller"}` as JSON on stdin and prints its result as JSON on stdout.

**Environment.** It gets `HEXDB_API` (the server's URL) and `HEXDB_TOKEN`, a session of the user who ran it. The session expires a minute after `timeout_seconds` and is revoked when the script ends, however it ends: finished, failed, timed out, or the request that ran it gone (a request timeout, a client that disconnected). The script runs in a clean environment in a temporary folder only the server's user can open, removed when it ends.

**Timeout.** It's stopped after `timeout_seconds`, counted from its start and covering its input, its output and its exit, so a script that never reads its input or writes before reading can't hold on longer. On Linux and macOS the script runs in a process group of its own, and the whole group is stopped; on Windows it runs in a job object of its own, closed when the run ends, which stops everything it started. If the server exits, the script dies with it. Stopping the process group is cleanup, not containment: on Linux and macOS a process the script starts can leave the group (`setsid`, a daemon that double-forks) and keep running after the timeout. Scripts aren't sandboxed (unlike plugins); they run as the server's user, so only administrators can register them, and they should be trusted like any other program on the server. Where that's too much, `functions.scripts = false` refuses them.

**Runtimes:**
- `python` runs the `python` (Windows) or `python3` interpreter.
- `javascript` runs `node`.
- `typescript` runs Node.js 22.6 or later with type stripping. The server logs at startup whether `functions.node` can (the full Docker image ships Node.js 26 LTS and Python 3).

```toml
[functions]
scripts = true          # false refuses script functions entirely
python = "python3"
node = "node"
```

### Schedules

```bash
curl -X POST http://localhost:7700/schedules -H "Content-Type: application/json" -d '{
  "name": "nightly-report", "function": "order_count", "params": {}, "cron": "0 2 * * *", "enabled": true }'
# or "every_seconds": 3600 (at least 10)
curl -X POST http://localhost:7700/schedules/nightly-report/run      # run now
```

**Timing.**
- Cron expressions are in UTC: minute, hour, day of month, month, day of week. `@hourly`, `@daily`, `@weekly` and `@monthly` also work.
- A schedule runs the function as the administrator who created it.
- Schedules run on the Overseer only, so a lattice runs each one once.

**Status.** Each schedule records its next run, last run, last status and error, last duration, and run count. Functions and schedules are stored in `_functions` and `_schedules`.

### Triggers

A trigger runs a function when documents in a tessellation are inserted, updated or deleted. Administrators manage them at `/triggers` (and on the Functions page).

```bash
curl -X POST http://localhost:7700/triggers -H "Content-Type: application/json" -d '{
  "name": "check-orders", "tessellation": "orders", "events": ["insert", "update"],
  "timing": "before", "function": "check_order", "filter": { "status": { "$ne": "draft" } } }'
```

| Field | Meaning |
| --- | --- |
| `tessellation` | The tessellation it watches |
| `events` | Any of `insert`, `update`, `delete` (default: all) |
| `timing` | `before` or `after` (default) |
| `function` | The function to run |
| `filter` | Only documents matching it: the new version, or for a before trigger on a delete, the stored one. After triggers see deletes without a document, so a filtered after trigger doesn't fire on deletes |
| `enabled` | `false` pauses it |

**Before triggers** run inside the write, before it commits, and must be script functions. The script prints one of:
- `null` or `{}` to let the write through;
- `{"document": {...}}` to store this document instead (the schema is checked after the trigger);
- `{"reject": "why"}` to refuse the write with 422 `trigger_rejected`.

A script that fails, or times out, refuses the write too. Before triggers apply to every write path: single documents, bulk writes, update-by-filter, upserts and transactions. The response shows the document as stored. A write that conflicts with another is planned again, so a before trigger may run more than once for one write; it must not have side effects. It adds the script's run time to every matching write, so keep it fast.

```python
# check_order: refuse negative totals, stamp the rest
import json, sys
t = json.load(sys.stdin)["trigger"]
doc = t["document"]
if doc.get("total", 0) < 0:
    print(json.dumps({"reject": "totals can't be negative"}))
else:
    doc["checked_by"] = t["user"]
    print(json.dumps({"document": doc}))
```

**After triggers** run once the write is committed, on the Overseer, from the change feed. They can use any kind of function: a transaction that writes a log entry, a script that calls a webhook. The runner's position in the feed is saved (`_trigger_cursors`), so after a restart it carries on where it stopped. A change may run twice after a crash, so make after triggers idempotent. A failure is recorded in the trigger's status, and the runner moves on to the next change.

**What the function gets.** A script reads `trigger` on stdin:

| Field | Meaning |
| --- | --- |
| `event` | `insert`, `update` or `delete` |
| `tessellation`, `id` | The document written |
| `document` | The new version (none for deletes) |
| `previous` | The stored version, for updates and deletes (before triggers) |
| `user` | Who wrote (before triggers) |

Other kinds of function receive the values their declared parameters name; for example, a transaction function with `id` and `event` parameters.

**Rules:**
- Triggers run as the administrator who created or last changed them.
- Writes made while a trigger runs, directly or through its script's API session, don't fire triggers, so triggers can't cascade or loop.
- Internal writes (schema migrations, replication) don't fire triggers either.
- `GET /triggers` shows each trigger with its status on this hex: runs, failures, refused writes, last run and last error.

## 18. Plugins

### Integrations: Slack and HubSpot

The `/integrations` API stores connections, notification rules and import jobs,
delivers rule notifications to Slack durably, and imports HubSpot contacts on a
schedule.

Administrators create and modify connections at `/integrations/connections`,
rules at `/integrations/rules`, and import jobs at `/integrations/imports`.
Each connection names an existing owner and a non-administrator user whose
current permissions govern its work. Administrators approve the credential,
principal and destination grants, and configure rules and jobs. A custom role
with the `integrations` permission can read configuration, pause or resume
connections, and pause, replay or discard deliveries, but cannot change grants
or credentials. The built-in `operator` role does not include that permission.

Credentials are write-only: provide `credential` when creating a connection
or rotating its secret; omit it on other updates. Reads return a fingerprint,
not the credential or webhook URL. Changing a connection's provider needs a new
credential. Rules select `document.created` events in named tessellations, a
filter, the fields to send and an approved destination. Import jobs specify
fields, a destination tessellation and a cron schedule.

**Slack.** A Slack connection's credential is an incoming webhook URL
(`https://hooks.slack.com/services/...`), which Slack binds to one channel.
Create one in a Slack app's Incoming Webhooks settings. A URL on another host is
refused when it's saved. Each delivery posts one message: the rule's name, then
each of the rule's `fields` on its own line, and, when the rule sets
`"link": true` and the lattice has a public address (`email.link_url`,
`oauth.resource` or `network.public_url`), a link that opens the document on the
admin UI's Documents page after a normal sign-in. Field values are escaped, so
they can't mention `@channel` or a user or add links, and link previews are off.
Long values are shortened to 500 characters and the message to 3,000.

A rule field that the connection user can see only masked, or not at all, is
never sent, not even masked: the delivery stops as `dead_letter` with
`field_protected`. This is checked again before every send, including a replay.

What Slack answers decides what happens next, and each delivery's `recovery`
says what an operator can do:

| Slack's answer | Delivery | What to do |
|---|---|---|
| Message accepted | `delivered` | Nothing |
| 429, rate limited | `retry`, after Slack's `Retry-After`; the connection's other deliveries wait as long | Nothing; they're sent when Slack allows (a replay sends now) |
| 503, or no connection made | `retry`, with backoff | Nothing; nothing was sent |
| `channel_is_archived` | `dead_letter` | Unarchive the channel or rotate the credential to another channel's webhook, then replay |
| `channel_not_found`, `no_service`, `invalid_token` | `dead_letter` | The channel or app was removed: create a new webhook, rotate the credential, then replay |
| Another 4xx | `dead_letter` | Check the rule, then replay or discard |
| Another 5xx, a timeout, or a dropped connection after sending | `outcome_unknown` | Slack may have posted it: look in the channel, replay only if it's missing (a replay can post it twice), otherwise discard |

The webhook URL and field values never appear in attempts, the audit log or
HexDB's logs; attempts keep only the outcome and its code.

**HubSpot contact imports.** An import job copies the approved properties of a
HubSpot account's contacts into one tessellation, on its `schedule` (a cron
expression), one way. Set up:

1. In HubSpot, create a private app (Development > Private apps, or a service
   key) with only the `crm.objects.contacts.read` scope, and copy its access token.
2. Create a HexDB user for the import, with write access to the destination
   tessellation only (not an administrator). Its row filters and field masks
   apply to every write.
3. Create a connection: `"provider": "hubspot"`, `account_id` naming the HubSpot
   account, the user as `principal_user_id`, the token as `credential`, and the
   destination in `destination_tessellations`.
4. Create the job at `/integrations/imports`:

```json
{ "id": "contacts", "name": "Contacts", "source_connection_id": "hubspot",
  "fields": ["email", "company", "lifecyclestage"], "rename": { "email": "contact_email" },
  "destination_tessellation": "crm_contacts", "schedule": "0 * * * *",
  "reconcile_hours": 24, "enabled": true }
```

`fields` are HubSpot property names; each is written to the document field of the
same name, or the one `rename` gives. `POST /integrations/imports/{id}/preview`
shows the first five contacts as they would be imported (masked as the caller may
read them) and writes nothing.

How it runs, on partition 0's Overseer (another Overseer resumes it after a
failover):

- *Identity.* Each contact's document ID comes from the HubSpot account, the
  object type and the contact's ID, so a replayed page, a changed email or another
  worker updates the same document, and the same contact ID in two accounts is two
  documents. Each document has an `import` field saying where it came from (the
  account, the contact's ID, when HubSpot last changed it), which run and origin
  wrote it, and its state. HexDB signs it with the lattice keys; a document whose
  `import` field isn't HexDB's own is overwritten with HubSpot's values.
- *Runs.* The first run is a backfill of every contact. Later runs read contacts
  changed since the last one (going back five minutes for HubSpot's search index).
  Every `reconcile_hours` (0: never) a run reads every contact again, then the
  archived ones. `POST /integrations/imports/{id}/run` starts a run now;
  `{"reconcile": true}` makes it a reconciliation.
- *Versions.* A contact is written only if HubSpot changed it after the document's
  version: an older one is skipped as stale, the same one changes nothing, so
  reading a page again adds no versions. Two different values with the same
  timestamp settle on the same one everywhere.
- *Notifications.* Backfilled and reconciled documents don't count as new for
  notification rules, and an update never does: only a contact created in HubSpot
  after the backfill notifies.
- *Checkpoints.* The run's place is saved with the lattice after each page's
  writes are durable. A run interrupted by a restart, a throttled API (it waits as
  long as HubSpot's `Retry-After` says) or a rejected token continues from the
  last page once it can.
- *Rejected records.* A contact the import user can't write (outside its rows, a
  field it may not change) is recorded by HubSpot ID and reason, without its
  values, and the run moves on. The next reconciliation tries it again.
- *Archives and merges.* An archived contact keeps its document, with
  `import.state` set to `archived`. A contact merged into another is marked
  `merged`, with `merged_into`. A contact that's absent from a scan without either
  is left as it was: HubSpot gives no evidence that it's gone, so the last known
  record stays.

`GET /integrations/imports/{id}/status` shows the run in progress, the last run's
counts (created, updated, unchanged, stale, rejected, archived, merged), the last
success, the sync lag (`lag_ms`: how far behind HubSpot the copy may be), the
last error with what to do about it (`credential_rejected`: rotate the token;
`missing_scope`: add the scope; `throttled`: it waits), and up to 100 rejected
records. The import reads HubSpot's CRM API version 3
(`/crm/v3/objects/contacts`), with the same outgoing-address checks as webhooks.

**How delivery works.**

- *Capture.* A document created in a tessellation that an enabled rule watches,
  and that matches the rule's filter, is recorded in the same commit as the write,
  so a write that succeeds has its event and one that fails has none. A creation
  that matches no rule's filter is not recorded at all. Only the fields a rule needs are kept (its filter
  and fields, and the fields the connection user's row filters read), sealed with
  the lattice key. Creations in tessellations no rule watches cost nothing. Each
  partition captures and delivers its own documents' events.
- *Authorization at send time.* Before each send the rule, connection,
  destination grant and the connection user's current permissions, row filters
  and field masks are checked again. A document the user can no longer read, or
  one that no longer matches the filter, is skipped; a paused rule or connection
  waits; a revoked grant or a field the user may not read stops the delivery with
  a reason. Outside partition 0, sending waits until partition 0's latest
  configuration and grants have arrived.
- *At most once per attempt.* A send is recorded before the provider is
  called. If the hex stops or the provider does not answer in time, the
  delivery becomes `outcome_unknown` and is never sent again automatically, since
  the provider may have accepted it. Failed sends are retried with backoff (or
  the provider's `Retry-After`, up to 24 hours) and, after 10 attempts, become
  `dead_letter`.
- *Provider waits.* When a provider asks a connection to wait (a 429 with
  `Retry-After`) or a send fails and is retried later, every delivery on that
  connection waits too, including ones captured meanwhile, so a rate limit is
  never hammered. A new Overseer keeps the wait. An operator's replay ends it.
- *Failover.* Deliveries are replicated with the partition. When its Overseer is
  lost, the new one carries on: waiting deliveries are sent once, and one that
  was being sent at that moment becomes `outcome_unknown`.
- *Bounded backlog.* When a partition holds `integrations.max_backlog` unfinished
  deliveries, capture stops and counts the events it misses, shown in the
  delivery status, until an administrator resumes it.
- *What sends nothing.* Updates and deletes, a creation that doesn't match the
  rule's filter, a rolled-back write, documents that existed before the rule was
  saved, and reconciling after a restore.
- *Restores.* A hex restored from a backup or a point in time holds all
  delivery, on every hex of its partition, until an administrator says what
  happens to the restored work: `resume` sends it, `mark_unknown` turns sends that
  may have happened before the backup into `outcome_unknown`.
- *History.* Finished deliveries (`delivered`, `skipped`, `discarded`) keep their
  state and attempts but not their fields, and are deleted after
  `integrations.retention_days`.

Delivery is managed per partition (a hex answers for another partition by
passing the request on):

| Request | What it does |
|---|---|
| `GET /integrations/delivery/{partition}` | Status (hold, missed events, backlog, what is captured, installed adapters) and up to 100 deliveries without their fields; `?finished=true` lists history; `after` takes the previous page's `next` |
| `GET /integrations/delivery/{partition}/{id}/attempts` | The delivery's attempts, 100 per page |
| `POST /integrations/delivery/{partition}/{id}/pause` | Stop a waiting delivery |
| `POST /integrations/delivery/{partition}/{id}/replay` | Send a paused, `outcome_unknown` or `dead_letter` delivery again; replaying an `outcome_unknown` one may duplicate a message the provider already accepted |
| `POST /integrations/delivery/{partition}/{id}/discard` | Give up on an unfinished delivery |
| `POST /integrations/delivery/{partition}/reconcile` | Administrators: `{"action":"release_hold","restored":"resume"}` (or `"mark_unknown"`), or `{"action":"resume_capture"}`, each with `"confirm":true` |

Every pause, replay, discard and reconcile is written to the audit log. A
partition is not removed while it still has unfinished deliveries. The status
includes `by_state`, the number of unfinished deliveries in each state.

Connections and rules can also be checked before anything is sent:

| Request | What it does |
|---|---|
| `POST /integrations/connections/{id}/test` | Slack: posts a test message to the webhook. HubSpot: reads one contact. Answers `{"ok", "code", "recovery"}` and is audited; works on a paused connection |
| `GET /integrations/connections/{id}/grants` | The connection user, whether it is usable, its allowed destinations, and for each tessellation it reads or writes: read and write permission, whether a row filter applies, whether any field is hidden or masked |
| `POST /integrations/rules/{id}/preview` | With `{"document_id"}`: the exact Slack message that document would send now, decided as the connection user, or why none (`no_match`, `paused`, `refused` with a code). Nothing is sent. The caller must be able to read the document and every field the rule sends |

None of these responses include a credential or webhook URL.

#### Admin > Integrations

Users with the `integrations` permission see Integrations under System in the
admin UI. It has five tabs:

- *Deliveries.* Choose a partition and see the counts by state (queued,
  retrying, sending, paused, outcome unknown, dead letters), any restore hold
  or capture stop with its reconcile actions (administrators), and each
  delivery with what to do about it. Pause, replay and discard work as above.
  Replaying an `outcome_unknown` delivery asks for confirmation, because the
  message may be posted twice.
- *Connections.* Test a connection, view its effective grants, and pause or
  resume it. Pausing stops new calls to the provider: queued deliveries and
  imports wait, and a send already in flight finishes and records its outcome.
  Administrators create connections, edit them, reconnect them with a new
  credential, and delete them. The credential field is write-only.
- *Slack rules.* Preview the message for a document ID. Administrators create,
  pause, resume, edit and delete rules.
- *HubSpot imports.* For each job: last success, lag, next run, the counts from
  the last run, the last error with what to do, and rejected contacts. Preview
  the first contacts, run the job now, or start a reconciliation.
  Administrators create and delete jobs.
- *Tess sources.* Test or disable a connection to an external MCP server (see
  [External MCP servers](#external-mcp-servers)). Administrators add, edit,
  enable and delete them, limit what they may read, store the shared credential
  (write-only) and approve each read.

```toml
[integrations]
max_backlog = 100000   # unfinished deliveries per partition before capture stops
retention_days = 30    # how long finished deliveries are kept
concurrency = 4        # sends in flight per hex (one at a time per connection)
slack_hosts = ["hooks.slack.com"]  # hosts a Slack webhook may be on
hubspot_api = "https://api.hubapi.com"  # HubSpot's API (change only for a relay)
mcp_relay = ""                   # reach MCP providers through a relay; it receives the credentials
private_networks = false  # true lets webhooks and the HubSpot API use http and private addresses (a relay)
```

#### Supported topologies

- *Single hex, and lattices with replicas.* Deliveries and imports run on the
  Overseer and are replicated with its data. After a failover the new Overseer
  continues them (see Failover above).
- *Partitioned lattices.* Each partition captures and delivers its own
  documents' events; the Deliveries tab and `/integrations/delivery/{partition}`
  show one partition at a time. HubSpot imports run on partition 0's Overseer and
  write each contact to the partition that owns it. Configuration lives on
  partition 0; other partitions wait for its latest revision before sending.
- *Restores and clones.* A lattice restored from a backup or a point in time
  holds delivery until an administrator reconciles it. A clone is a restore.
- *Not supported.* Two lattices sharing one webhook or one HubSpot import into
  the same destination: each would post or write on its own.

#### Upgrading to 3.2

Nothing to do. Integrations start empty, and a lattice without connections
behaves as in 3.1. Existing review alert channels (`alerts.chat`), plugins,
users, keys and roles are kept as they are. Upgrade every hex of a lattice
before creating connections: only 3.2 hexes deliver, so a failover to a 3.1
hex would stop delivery.

#### Troubleshooting

| What you see | Why | What to do |
|---|---|---|
| Nothing posts; deliveries `pending` | The rule or connection is paused, or delivery is held after a restore | Resume it, or reconcile the hold (Deliveries tab) |
| Deliveries `retry` with `429` | Slack is rate limiting the webhook (about one message a second) | Nothing; the connection waits as long as Slack asks |
| `dead_letter` with `field_protected` | A rule field is masked or hidden for the connection user | Give that user read access to the field, or remove it from the rule, then replay |
| `dead_letter` with `channel_is_archived`, `channel_not_found`, `no_service`, `invalid_token` | The channel or Slack app changed | See the Slack table above, rotate the credential, replay |
| `outcome_unknown` | Slack may have posted it (a timeout or dropped connection after sending, or marked after a restore) | Look in the channel; replay only if it's missing |
| Capture stopped at the backlog limit | `integrations.max_backlog` unfinished deliveries | Fix the cause, discard what isn't needed, then resume capture; events in between are missed |
| Import `credential_rejected` or `missing_scope` | The HubSpot token was revoked or lacks `crm.objects.contacts.read` | Reconnect with a new token; the run continues from its checkpoint |
| Import `throttled` | HubSpot's rate limit | Nothing; it waits as HubSpot asks |
| Rejected contacts | The import user can't write those rows or fields | Fix its permissions; the next reconciliation retries them |
| A rule never fires for imported contacts | Backfilled and reconciled contacts aren't new | Expected: only contacts created in HubSpot after the backfill notify |

#### Performance

Measured with `hexdb_bench integrations` on one Windows machine (Intel
i9-12900H, 3 rounds, rotating order), 2,000 single inserts then 4,000 from 8
clients on a single hex, against 3.1.7 on the same machine
(`bench/results/integrations-windows-3.1.7-3.1.7+24a0468.md`):

| Integrations | Insert p95 (one client) | Insert p95 (8 clients) | Writes/s |
|---|---|---|---|
| 3.1.7 | 3.29 ms | 5.08 ms | 743 |
| 3.2, none configured | 3.16 ms (-4.0%) | 5.23 ms (+3.0%) | 798 |
| 3.2, rule watching the tessellation, no match | 3.26 ms (-0.9%) | 5.04 ms (-0.7%) | 808 |
| 3.2, every write notifies, Slack throttled | 4.87 ms (+48%) | 6.69 ms (+32%) | 534 |

Each round's p95 is in the report; they varied by up to 14% between rounds
with no rule matching (25% when every write notifies). When every write notifies, each write
also records its event, and the worker's commits share the disk with the
writes. With Slack throttled to 20 messages a second, the 5,870 messages queued
by the end of the writes took 402 s to drain (about 15 a second, one at a time
on the connection), every message posted once, with no dead letters, and the
server's memory was about 45 MB higher while the backlog was queued.

#### Testing with your own Slack and HubSpot

The end-to-end tests run against simulated providers. Two opt-in tests use real
ones and print only redacted evidence (states, attempt counts and codes):

```powershell
$env:HEXDB_TEST_SLACK_WEBHOOK = "https://hooks.slack.com/services/..."   # a test channel
$env:HEXDB_TEST_HUBSPOT_TOKEN = "pat-..."                                # a test account, contacts read only
cargo test -p hexdb_tests --test integrations -- --nocapture real
```

The upgrade rehearsal runs a previous release's `hexdb_api` on a configured
lattice, then this build on the same data:

```powershell
$env:HEXDB_TEST_PREVIOUS_SERVER = "C:\path\to\hexdb-v3.1.7\hexdb_api.exe"
cargo test -p hexdb_tests --test integrations_rehearsal
```

The performance gate compares a previous release with this build:

```powershell
cargo run --release -p hexdb_bench -- integrations <previous hexdb_api> <this hexdb_api> 3 --limit 20
```

Plugins extend HexDB without changing it. Each is a folder with a `plugin.toml` manifest, listed in the registry (`plugins.registry`, default `plugins.json` next to the config file):

```json
{
  "@streams/kafka": { "path": "./plugins/streams/kafka", "enabled": true },
  "@sinks/otlp":    { "path": "./plugins/sinks/otlp", "enabled": false }
}
```

`hexdb plugins add|remove|list` edits the registry. Changes take effect at the next start.

### What a plugin receives

| `type` | Receives |
| --- | --- |
| `stream` | Every committed change to user tessellations, in order, in the same JSON as `/changes`. `tessellations = [...]` narrows it; `audit = true` adds the audit trail |
| `logs` | Server log records. `[logs] level = "info"` and `targets = ["hexdb_core::network"]` filter them |
| `metrics` | A metrics sample every 15 seconds |
| `source` | Nothing; the plugin brings data in through the API |

### How it runs

```toml
command = ["node", "index.mjs"]   # a process in the plugin folder: one JSON payload per line on stdin
acks = true                       # stream plugins: it acknowledges deliveries (see Delivery guarantees)

# or a webhook: payloads POSTed in batches as a JSON array
[webhook]
url = "https://example.com/hexdb"
headers = { Authorization = "Bearer ..." }
batch_size = 100

# or the built-in OpenTelemetry exporter, for logs or metrics
builtin = "otlp"
[otlp]
endpoint = "http://localhost:4318"
service_name = "hexdb"
```

**Process plugins.**
- A process's stdout and stderr go to the HexDB log, tagged with the plugin ID.
- It's restarted five seconds after it exits.
- Output lines over 64 KB are cut.
- When the server exits, its plugins exit too. On Linux this uses a parent-death signal; on Windows a job object.

**Webhooks** must be `http` or `https` URLs. Redirects aren't followed.

**The built-in `otlp` exporter** sends OTLP/HTTP JSON to `/v1/metrics` or `/v1/logs`. The OpenTelemetry Collector, Grafana Alloy, Datadog, Dynatrace, Honeycomb and New Relic accept it.

Plugins run on the Overseer only, so a lattice delivers each payload once. `GET /plugins` and the Plugins page show each plugin's state, deliveries, restarts and last error.

### API access

```toml
[access]
role = "writer"
tessellations = ["customers"]
```

With `[access]`, HexDB creates a user `plugin-<id>` holding exactly that role. It issues a fresh API key each time the plugin starts and revokes the older ones. The process gets the key as `HEXDB_API_KEY` and the server's URL as `HEXDB_API`. The key is never stored in plaintext. Source and enricher plugins use this to write through the API like any client.

### Delivery guarantees

A plugin's saved position is where it starts again after a restart, so it only moves past changes known to be delivered.
- **With `acks = true`** in plugin.toml, the plugin prints `{"ack": <seq>}` on stdout once its destination has accepted every change up to that `seq` (the SDK's `ack(change)` does this). The position moves only to what was acknowledged, so a plugin that fails, however long after reading a change, gets every unacknowledged change again. This is at-least-once delivery end to end. HexDB stops sending once 10,000 changes are unacknowledged, until acks catch up. The bundled Kafka, Kinesis, AI keywords and change-logger plugins acknowledge.
- **Without acks**, a change counts as delivered once the plugin has stayed up for a full second after it was written to its stdin. A plugin that fails right after reading (or before reading what's still in the pipe) gets it again; one that loses a change later than that needs acks.
- What was written to the plugin but not delivered is never saved as its position when it stops or fails.
- Each plugin's position is saved in the `_plugin_cursors` system tessellation, about once a second and when it stops.
- A restarted plugin continues from there, reading older changes from the change history.
- A change may be delivered twice after a crash, so make consumers idempotent (use `seq`).
- A new plugin starts at the current end of the feed, and that starting point is saved at once, so a plugin that fails before its first delivery still gets everything from then on.
- After a failover or handover, the new Overseer has a history of its own. A plugin continues from where the new Overseer's history holds the old one up to its position (some changes may come again: deduplicate on `seq`). When the new Overseer doesn't continue that history, or no longer keeps that far back (the same for a plugin that was stopped longer than the history kept), the plugin doesn't skip what it missed: it waits, delivering nothing, with `state` `needs_resync` in `GET /plugins` and the reason in `last_error`, until an administrator chooses with `POST /plugins/{id}/resync`:
  - `{"from": "end"}` continues from the end of the history now; the changes it missed stay missed.
  - `{"from": "snapshot"}` first sends every current document of the plugin's tessellations, as changes with `"event": "snapshot"` and `"op": "put"`, then continues from there. A plugin that fails during the snapshot gets all of it again; deleted documents aren't sent, so a destination that keeps them should delete what the snapshot doesn't mention.

Logs and metrics are delivered from the moment the plugin starts.

### Isolation

A process plugin runs in its own folder with a clean environment. It gets only:
- `PATH` and the basic variables a runtime needs;
- the manifest's `[env]`;
- the server variables named in `pass_env`;
- the `HEXDB_*` variables HexDB sets.

The server's own `HEXDB_*` variables (which may hold keys) are never passed. When the lattice uses a private CA, `NODE_EXTRA_CA_CERTS` and `REQUESTS_CA_BUNDLE` point at it.

**The sandbox.** Since 2.5, every process plugin runs in a sandbox. HexDB starts it through its own executable (`hexdb --sandbox-exec`), which restricts itself and then runs the plugin's command. A sandboxed plugin can:
- read its own folder, the system folders a runtime needs, and the private CA file;
- read and write its data folder, `HEXDB_PLUGIN_DATA`. This is `<data directory>/plugin-data/HexDB.Plugin.<id>`, it survives restarts, and it is also the plugin's `HOME` (`USERPROFILE` on Windows). Its `tmp` subfolder is `TMPDIR`/`TEMP`/`TMP`;
- use nothing else unless its manifest asks for it:

```toml
[sandbox]
network = true            # outbound connections (implied by [access], which needs the API)
read = ["../../sdk"]      # more folders to read, relative to the plugin's folder
write = ["./logs"]        # folders to write (created if missing)
memory_mb = 1024          # the default; 0 for no limit
```

The memory limit covers everything the plugin maps, not just its heap. Node.js needs headroom for its compiled code, so keep Node plugins at 512 MB or more: at 256 MB, V8 can stop with "out of memory" while compiling.

A manifest that asks to read or write HexDB's data directory, its config files or its TLS key (or a folder containing them) is invalid. To run a plugin with the server's full privileges instead, set `"sandbox": false` on its registry entry. HexDB logs a warning when it starts one. The Plugins page and `GET /plugins` show `sandboxed` for each plugin.

What the sandbox enforces depends on the platform:
- **Linux.** Landlock confines the file system: `/usr`, `/lib`, `/bin`, `/etc`, `/proc`, `/sys` and `/dev` are readable, but HexDB's own config files and data stay out even when they're inside those folders. The command's folder and the folders granted above are also allowed. A seccomp filter refuses sockets without `network`; with it, only IPv4, IPv6 and netlink are allowed, never Unix sockets. The filter also refuses signals to other processes (so a plugin can't stop its own child processes either), ptrace, io_uring, mounts, namespaces, BPF, keyrings and kernel modules. The memory limit is an rlimit, and the plugin can't gain privileges. Kernels older than 5.13 have no Landlock: the plugin gets everything else, and its log says file access isn't restricted. Linux 6.12 and later also scope signals and abstract sockets through Landlock.
- **Windows.** The plugin runs in an AppContainer named `HexDB.Plugin.<id>`. It can read only what every AppContainer can (Windows, Program Files) plus the folders HexDB grants it. HexDB grants them by adding the container to their ACLs the first time. With `network` it gets the internet and private-network capabilities. Windows keeps AppContainers off localhost, which includes the HexDB API, until an administrator exempts them. HexDB does this itself when it runs as an administrator or as the service. Otherwise the plugin's log gives the command: `CheckNetIsolation.exe LoopbackExempt -a -n=HexDB.Plugin.<id>`. A job object holds the memory limit. The command must be an `.exe` (`node`, `python`), not a `.cmd` or `.bat` script.
- **macOS.** Only the memory limit.

What a hex actually enforces is probed when it starts, not assumed: `GET /plugins` shows it under `sandbox` (`isolation`, whether `filesystem` and `network` access are restricted, and why), and the log says so at startup. To refuse to run plugins where file access can't be restricted (a Linux kernel without Landlock, macOS) rather than run them with less, set:

```toml
[plugins]
require_full_sandbox = true   # sandboxed plugins don't start without file-system confinement
```

Things that change for plugins written before 2.5:
- Keep state in `HEXDB_PLUGIN_DATA`, not the plugin's folder. The SDK's `readState`/`saveState` do this, and they still read a state file left in the folder by an older version.
- Credentials files in your home folder (`~/.aws`) aren't readable. Pass keys through `pass_env`, or grant the folder with `read`.
- A plugin that imports the shared SDK needs `read = ["../../sdk"]`.

All the bundled plugins declare what they need.

On Unix, HexDB refuses a registry or manifest that other users can write. Keep the registry and plugin folders writable by administrators only: the manifest decides what the sandbox allows.

### Writing a plugin

The SDK [plugins/sdk/hexdb-plugin.mjs](plugins/sdk/hexdb-plugin.mjs) has no dependencies:

```js
import { payloads, api, log } from "../../sdk/hexdb-plugin.mjs"

for await (const change of payloads()) {          // stream, logs and metrics plugins
  if (change.op === "put") log("order", change.id, change.document.total)
}

await api().post("/orders", { total: 12 })         // plugins with [access]
```

`api()` retries safely: document writes (insert, bulk, upsert, update and delete by filter, replace, patch, delete) and transactions carry an `Idempotency-Key`, the same on each try, so one whose answer was lost (502, 503, a dropped connection, a timeout) is sent again and applied once. Other writes (queue sends, stream publishes, function runs, administration) aren't sent again after an uncertain answer, since the server doesn't apply them once per key; give queue messages a `dedupe_key` to make their retries safe. A 429 is retried for any request, honoring `Retry-After`. Pass your own key (`insert(tessellation, doc, key)`, or the header) to make a document write safe to repeat across restarts too.

Any language works: read JSON lines from stdin, and use `HEXDB_API` and `HEXDB_API_KEY` for the API. Variables a plugin gets: `HEXDB_PLUGIN_ID`, `HEXDB_PLUGIN_TYPE`, `HEXDB_API`, `HEXDB_API_KEY` (with `[access]`), `HEXDB_PLUGIN_DATA` (its writable folder), plus its `[env]`. The SDK's `dataFile(name)`, `readState(name, fallback)` and `saveState(name, state)` keep JSON state there.

### Example plugins

All of these are listed, disabled, in [plugins.json](plugins.json).

| Plugin | Type | What it does |
| --- | --- | --- |
| [examples/change-logger](plugins/examples/change-logger) | stream | Logs each change; the minimal example |
| [streams/kafka](plugins/streams/kafka) | stream | Produces changes to Kafka, keyed by document ID |
| [streams/kinesis](plugins/streams/kinesis) | stream | Puts changes on an Amazon Kinesis stream |
| [sinks/otlp](plugins/sinks/otlp) | metrics | Metrics to an OTLP endpoint (built in) |
| [sinks/log-file](plugins/sinks/log-file) | logs | Writes log records to rotating JSON-lines files |
| [sinks/http-logs](plugins/sinks/http-logs) | logs | Posts log records to an HTTP collector (Splunk HEC, Logstash, ...) |
| [sources/postgres](plugins/sources/postgres) | source | Copies a PostgreSQL table and keeps it in sync by an updated-at column |
| [sources/mssql](plugins/sources/mssql) | source | The same for SQL Server |
| [sources/s3](plugins/sources/s3) | source | Imports JSON and JSON-lines objects from an S3 bucket |
| [sources/s3-files](plugins/sources/s3-files) | source | Copies files from S3 or an S3-compatible store (R2, B2, Wasabi, MinIO) into a files tessellation |
| [sources/azure-files](plugins/sources/azure-files) | source | The same from an Azure Blob Storage container |
| [sources/gdrive-files](plugins/sources/gdrive-files) | source | The same from a Google Drive folder (read-only access) |
| [sources/dropbox-files](plugins/sources/dropbox-files) | source | The same from a Dropbox folder (read-only access) |
| [enrichers/ai-keywords](plugins/enrichers/ai-keywords) | stream | Adds keywords to new documents with the lattice's AI provider |

### Importing files

The four `*-files` source plugins copy files you already have elsewhere into a files tessellation, where they're read, thumbnailed, tagged and searchable like any upload. Folders are kept: an object `photos/2024/a.jpg` under the source's prefix or folder becomes `TARGET/TARGET_FOLDER/photos/2024/a.jpg`. Each file is copied once per version at the source (an S3 or Azure ETag, a Drive checksum, a Dropbox revision); a file that changes there comes in as a new version. What's been copied is remembered in a state file in the plugin's data folder (`HEXDB_PLUGIN_DATA`), so restarts don't copy again. `POLL_SECONDS` sets how often each looks for new files (0: once).

Setting one up:

1. `npm ci` in the plugin's folder (it installs the versions in its package-lock.json) (S3 and Azure; Drive and Dropbox need nothing).
2. Credentials go in the HexDB process's environment, never in `plugin.toml`; each manifest's `pass_env` names the variables it passes on (`AWS_ACCESS_KEY_ID`/`AWS_SECRET_ACCESS_KEY`, `AZURE_STORAGE_CONNECTION_STRING`, `GDRIVE_CLIENT_ID`/`_SECRET`/`_REFRESH_TOKEN`, `DROPBOX_APP_KEY`/`_SECRET`/`_REFRESH_TOKEN`). For Drive and Dropbox, `node connect.mjs` in the plugin's folder signs in with your own app (read-only access) and prints the refresh token.
3. Set the source (bucket, container, folder ID or Dropbox folder), `TARGET` and `TARGET_FOLDER` in the manifest's `[env]`, and grant the plugin's `[access]` role the target tessellation (`writer` includes `upload`).
4. Enable it in the registry. It runs as its own user (`plugin-sources-s3-files`, ...), so its role decides where it may write, and an upload quota on that user caps how much it copies.

### Plugin FAQ

**My plugin doesn't start.** Check the Plugins page and the Logs page (filter by the plugin ID). Common causes: `enabled` is false, `plugins.enabled` is false in the config, the command isn't on `PATH` (use an absolute path), or Node dependencies weren't installed (`npm install` in the plugin folder).

**Does a plugin see changes made while it was down?** A stream plugin does, as long as the change history reaches back that far.

**Can a plugin write back to the tessellation it watches?** Yes, with `[access]`. Guard against loops: skip changes your plugin made, for example by checking a field it sets.

**How do I ship the audit trail to a SIEM?** Use a `stream` plugin with `audit = true` and `tessellations = []` (or just `_audit`).

### External MCP servers

HexDB can connect to other companies' MCP servers. (Its own MCP server, at
`/mcp`, is separate and offers none of their tools.) An administrator makes a
connection, stores a credential for it, tests it and approves what it may read.
Nothing is sent anywhere until `integrations.mcp.enabled` is on, and a
connection starts disabled.

Open **Integrations → Tess sources** to set up a source. The
[16 provider guides](docs/README.md) include example inputs and the
results to check in **Explore**. If your installer omits the `docs`
folder, use the [online guides](https://github.com/dreaminhex/hexdb/tree/main/docs).

1. Select *Add source* and choose a provider. HexDB supplies fixed endpoints.
   For Azure Cosmos DB, Snowflake and Databricks, enter the HTTPS MCP address
   for your own account or workspace. See [Cloud sources](#cloud-sources).
2. Use a read-only personal access token for GitHub. For Atlassian, enter your
   site and service account credentials. Paste links to boards and space homepages
   or enter board numbers and space keys. You can also grant individual issue
   keys and page IDs. Microsoft Learn and AWS require no credential.
3. *Connect* saves it, turns `integrations.mcp.enabled` on if it was off, and
   tests it, calling none of the server's tools. If that fails, correct what you
   pasted and connect again; *Cancel* removes it.
4. *Allow and turn on* what Tess may read there. Nothing else the server offers
   is ever used.

Only administrators can use it until you choose roles. Expand a role for its
permissions. People also need chat permission to use Ask Tess. Use *Manage
access* to change roles or resources later. *Save and review reads* saves
Atlassian access and opens the operation review. Check the reads and select
*Save approved reads*. The menu beside a source replaces its credential or
deletes it. With OAuth you enter a registered application's client ID and sign in.

For open work, grant a Jira board and approve its board read. Tess can list
up to 50 open issues across the board and backlog with their keys, summaries
and statuses. The list covers the team. For Confluence, approve the space
listing for up to 50 current page titles and IDs. Also approve page reads to
read a page from that list by naming it or giving its ID. The page must still
belong to the approved space. Existing single-item grants stay in effect.

| Provider | Credential |
|---|---|
| `microsoft-learn`, `aws` | None |
| `github` | `bearer`: a personal access token, or `oauth` |
| `atlassian` | `client_credentials`: an OAuth 2.0 service account's ID and secret; `oauth`; or `bearer` |
| `stripe`, `notion`, `sentry`, `supabase`, `linear` | `oauth` |
| `azure-cosmos-db`, `google-bigquery` | `bearer` with a Microsoft Entra or Google Cloud access token |
| `snowflake`, `databricks`, `neon` | `bearer` with a Snowflake programmatic access token, Databricks workspace token or Neon API key |
| `mongodb-atlas` | `client_credentials` with the client ID and secret from a read-only Atlas MCP configuration |
| `confluent-cloud` | `basic` with a Cloud API key as `client_id` and its secret as `client_secret` |
| `custom` | None, `bearer` or `oauth`; you give the address (`endpoint`) |

Live checks passed for Microsoft Learn, AWS Knowledge, Neon, MongoDB Atlas,
Google BigQuery, Snowflake and Azure Cosmos DB.
The Neon preview and direct read matched the project ID, name, region and
PostgreSQL version returned by Neon's project API. For Atlas, both reads
returned the same cluster state, pause status and MongoDB version.
For BigQuery and Snowflake, both reads matched all three column names in
the source table. HexDB rejected a different table and an extra argument
for each provider. In Azure Cosmos DB, both reads listed only `orders` in
`inventory`. HexDB rejected another database and an unexpected field.
The five OAuth-only presets, Confluent Cloud and Databricks have passed
simulated tests. Check discovery and preview a read with your own
account before granting roles. A missing or
incompatible tool stays off.

What a connection may read is a list, `resources`. A credential that can see
more doesn't widen it. An empty list grants no resource-specific reads.

| Provider | An entry | What it reads |
|---|---|---|
| `microsoft-learn` | None | Searches Microsoft's public documentation, using only words from the question |
| `github` | `dreaminhex/hexdb`, the only one in 3.3 | The latest release |
| `atlassian` | `site:example.atlassian.net`, then `board:2`, `space:TEAM`, `space:123`, `jira:OPS-12` or `confluence:<page ID>`. HexDB adds the cloud ID (`cloud:<cloud ID>`). `confluence:<space ID>/<page ID>` also pins a page to that space | Open board issues, published space pages, individual issues and pages |
| `stripe` | `sandbox:<invoice ID>` | A sandbox invoice's status and amount |
| `notion` | A page ID | The page's title and text |
| `sentry` | `organization/project/issue`, all in one project | An issue's status, title and event count |
| `supabase` | `development:<project ID>`, one project | Table and column names, no rows |
| `linear` | An issue, such as `ENG-12` | Its status |
| `aws` | None | Searches public AWS documentation using words from the question |
| `azure-cosmos-db` | `inventory` | Container names in that database |
| `google-bigquery` | `demo-project.sales.orders` | Top-level column names in that table |
| `snowflake` | `ANALYTICS.PUBLIC.ORDERS` | Column names in that table |
| `databricks` | `main.sales.orders` | Unity Catalog column names in that table |
| `mongodb-atlas` | `0123456789abcdef01234567/Cluster0` | Cluster state, pause status and MongoDB version |
| `neon` | `quiet-river-12345678`, one project | Project name, region and PostgreSQL version |
| `confluent-cloud` | `env-abc12/lkc-xyz34` | Kafka cluster phase, cloud and region |
| `custom` | None: each tool has its own limits (below) | The fields you name |

| Request | What it does | Who |
|---|---|---|
| `GET /integrations/mcp/providers` | The providers and their addresses | `integrations` |
| `GET /integrations/mcp/connections`, `.../{id}` | Connections, with the last test's result | `integrations` |
| `POST /integrations/mcp/connections` | Create a connection with `id`, `provider`, `label`, `auth`, `roles`, `resources` and, for Custom or a provider with `requires_endpoint`, `endpoint` | admin |
| `PATCH .../{id}` | Change `label`, `roles`, `resources`, `operations` (the approved reads, each `id` and `fingerprint`, and `policy` for a custom server), `calls_per_day`, `enabled` or a custom or tenant `endpoint`. Include the current `revision` | admin, or `integrations` to disable only |
| `DELETE .../{id}` | Delete it and every credential stored for it | admin |
| `PUT .../{id}/credential` | Store or replace a credential: `kind` with `token`, or with `client_id` and `client_secret`; `"shared": true` for everyone the connection allows | admin for a shared one; users with one of the connection's roles for their own |
| `GET .../{id}/credential` | Kind, version, state and time of the stored credentials, never their contents | admin: all; others: their own |
| `DELETE .../{id}/credential` | Delete your own, or the shared one with `?shared=true` | as for storing |
| `POST .../{id}/test` | Sign in, count the server's tools, call none of them | `integrations` |
| `POST .../{id}/discover` | The reads HexDB has for this server, each with its `state` and `fingerprint`; calls none of the server's tools | admin |
| `POST .../{id}/oauth/start`, `.../oauth/finish` | Sign in at the provider as yourself; the admin UI's *Sign in* does both | users with one of the connection's roles |
| `POST .../{id}/read` | Run one approved read without AI: `operation` and `input` | `integrations`, with one of the connection's roles |

A user's own credential is used before the shared one. A service account is
always shared.

*OAuth.* Register an application with the provider, using the callback address
the admin UI shows, and paste its client ID (and secret, if it has one) when you
connect. It reads nothing itself: each user signs in with their own
account, under *Tess sources* or on the Ask Tess page, and reads only what that
account may see. Set `email.link_url` to the lattice's public `https` address
first, and open the admin UI there. A sign-in lasts ten minutes and has to be
started again after a failover. Replacing the application signs everyone out.

*Custom servers.* HexDB offers only tools that say they only read, have a name
starting with `get_`, `read_`, `lookup_`, `fetch_` or `list_`, and take one text
argument. For each one you approve, list the values it may send and the fields
that may come back. Everything else in an answer is dropped. A tool's name and
description are the server's own claims, so check what it does first.

*Approval.* An approval is for the tool as the server described it then: its
name, its arguments and whether it says it only reads. If the provider changes
any of these, the read shows as *changed* and stops until an administrator
approves it again. *Not offered* means this credential doesn't get the tool, and
*doesn't fit* that the tool now needs something HexDB doesn't send.

*Explore sources.* In Ask Tess, choose **Explore sources**. In Integrations,
choose **Explore** on a source. Choose a board to see open Jira issues, filter
by status or search by key or summary. Choose a space to browse published
Confluence pages by title or ID. Follow a link to open an item at its source.
Filters apply to the returned list. A notice tells you when more items may
exist. Previews check your current permissions and approved reads and use
no AI tokens. Custom reads are available through chat.

*With Tess.* The Ask Tess page previews the source for the next question.
*Auto* matches Jira, Confluence and GitHub questions to a single authorized
source. When several match, choose one. *Lattice only* disables external
lookups. Ask “What can you see?” for an access summary with links to approved
issues and pages. Ask for a page by number, such as “What's on page 65958?”
Tess can also use a reference like “What's its title?” after a single verified
page. **Auto** previews the source before you send. One question can use one
connection. Simple board and space lists, counts and page previews can use the approved result
directly. For other questions, Tess sends the results to the lattice's AI
provider, like the data it looks up here. The answer lists its sources with
links and the time of each read. If you scroll up while Tess is writing, choose
**Latest message** to follow the reply again.

*What protects a credential.* It's encrypted with the lattice key and bound to
its connection, user and address. No API returns it, and it isn't in errors,
logs or the audit trail, which records who stored, replaced, deleted or tested
one and its version. Replacing one takes effect on the next call. Changing a
custom or tenant address disables the connection and deletes its credentials
and approvals. Deleting a user deletes
theirs. Deleting a credential in HexDB doesn't revoke it at the provider; do
that there too.

*Where it's used.* Only the Overseer (partition zero's, in a split lattice)
opens credentials and calls the servers. Every hex, the Oracle included, holds
the encrypted records and the lattice key, so this is a rule in HexDB's code,
not cryptographic isolation: protect an Oracle like any other hex. A service
account's access tokens are kept in the Overseer's memory only.

*After a restore or a clone,* every connection is disabled and every credential
must be entered again, so a copy never uses the original's.

*What a call may do.* `https` to public addresses only, no redirects, 3 seconds
to connect and 10 in all, at most 1 MiB per answer. For servers on your own
network, set `private_networks` under `[integrations]`; it also allows `http`,
which sends the credential unencrypted.

*How often.* A connection makes at most 30 calls a minute, and `calls_per_day` in
all (500 unless you change it; the count starts again at midnight UTC). When a
provider limits requests, HexDB sends it nothing for as long as it asks, up to an
hour; reads meanwhile fail with `mcp_throttled`.

A failed test or read says why (`code`): `mcp_reauthorization_required` (enter the
credential again), `mcp_denied` (its scopes or access), `mcp_throttled`,
`mcp_timeout`, `mcp_unavailable`, `mcp_destination_blocked`,
`mcp_unsupported_version` or `mcp_invalid_response`. A read can also give
`mcp_operation_not_approved`, `mcp_tool_changed` (approve it again),
`mcp_argument_refused` (it asked for something outside the connection's limits,
or used search words that aren't in the question) or `mcp_limit_reached`.

#### Cloud sources

Choose the source explicitly in **Ask Tess** or open **Explore** on its
Integrations card. Explore needs `ai.chat.enabled` and the `chat` permission.
It works without an AI provider. Select a resource from the list or type search terms for
AWS. Only AWS uses words from the question. The other seven send approved
identifiers. HexDB keeps at most 100 container or column names and sets
`truncated` when it omits names. No read accepts SQL, document contents,
cluster endpoints or connection strings as inputs.

| Source | Setup | Example for `POST .../{id}/read` |
|---|---|---|
| [AWS Knowledge](https://awslabs.github.io/mcp/servers/aws-knowledge-mcp-server) | Use public documentation search. Only links on `docs.aws.amazon.com` are returned. | `{"operation":"aws.search","input":{"query":"S3 lifecycle rules"}}` |
| [Azure Cosmos DB](https://learn.microsoft.com/en-us/azure/cosmos-db/gen-ai/hosted-mcp-server-setup) | For NoSQL, copy the endpoint from **AI Capabilities → Hosted MCP**. It looks like `https://<account>.<region>.dbinference.azure.com/mcp/cosmosdb`. | `{"operation":"cosmos.containers","input":{"database":"inventory"}}` |
| [Google BigQuery](https://docs.cloud.google.com/bigquery/docs/reference/mcp/tools_list/get_table_info) | Grant access to table metadata. Use project, dataset and table IDs separated by dots. | `{"operation":"bigquery.table","input":{"table":"demo-project.sales.orders"}}` |
| [Snowflake](https://docs.snowflake.com/en/user-guide/snowflake-cortex/cortex-agents-mcp) | Use the managed server address ending in `/api/v2/databases/<db>/schemas/<schema>/mcp-servers/<name>`. Configure the function below and grant the reader role `REFERENCES` on the approved table. | `{"operation":"snowflake.table","input":{"table":"ANALYTICS.PUBLIC.ORDERS"}}` |
| [Databricks](https://docs.databricks.com/aws/en/agents/mcp-tools/built-in-mcp-services) | Use your workspace host and `/api/2.0/mcp/functions/main/hexdb/table_schema`. Configure the function below. | `{"operation":"databricks.table","input":{"table":"main.sales.orders"}}` |
| [MongoDB Atlas](https://www.mongodb.com/docs/mcp-server/remote-mcp/access-models/) | Use the MCP configuration's inbound service account. Enter the 24-digit hexadecimal project ID, a slash and the cluster name. | `{"operation":"atlas.cluster","input":{"cluster":"0123456789abcdef01234567/Cluster0"}}` |
| [Neon](https://neon.com/docs/ai/neon-mcp-server) | HexDB scopes the read-only endpoint to the selected project and the projects tool category. | `{"operation":"neon.project","input":{"project":"quiet-river-12345678"}}` |
| [Confluent Cloud](https://docs.confluent.io/cloud/current/ai/ai-tools/managed-mcp-server.html) | Use the global endpoint and a Cloud API key with permission to read the cluster. | `{"operation":"confluent.cluster","input":{"cluster":"env-abc12/lkc-xyz34"}}` |

Replace bearer tokens when they expire. HexDB obtains and renews the
short-lived access token for the Atlas service account automatically.
Never put tokens in addresses, resource lists or questions.

For Azure Cosmos DB, use the same Microsoft Entra identity for all three
permissions in the [hosted MCP setup guide](https://learn.microsoft.com/en-us/azure/cosmos-db/gen-ai/hosted-mcp-server-setup).
Grant **Cosmos DB Built-in Data Reader** on the approved database. This
permits document reads, so use an empty test database for verification.
Find the companion inference account in the test resource group. Its name
and region can differ from those of the database account. Check existing
assignments before granting **Inference Account Operator**. This
[management role](https://learn.microsoft.com/en-us/azure/cosmos-db/gen-ai/generate-embedding)
can modify or delete an inference account. Scope it to the companion
account. At that same scope, assign a custom role with only the
[`Microsoft.InferenceService/inferenceAccounts/mcp/cosmosDb/tools/listCollections/read` action](https://learn.microsoft.com/en-us/azure/cosmos-db/gen-ai/hosted-mcp-server#tool-permissions).
Approve only the container list operation for that database in HexDB.

The [Azure Cosmos DB walkthrough](docs/azure-cosmos/README.md) covers
the test account, empty container, permissions and cleanup. In **Explore**,
select `inventory` and check that it returns just `orders`.

For BigQuery, enable the BigQuery API and use a dedicated identity with
[permission to call MCP tools](https://docs.cloud.google.com/bigquery/docs/use-bigquery-mcp)
and [read the table's metadata](https://docs.cloud.google.com/bigquery/docs/reference/rest/v2/tables/get).
The `bigquery` OAuth scope can permit writes, so restrict the identity's IAM
permissions. Enter a short-lived access token and approve only `get_table_info`
for the intended table. In **Explore**, compare the column names with the
table's **Schema** tab. This check works on an empty table.

For MongoDB Atlas, open **Security → Project Access Manager → Service
Accounts**. Under **Atlas Managed MCP**, create a project configuration with
**Project Read Only** and keep read-only mode enabled. Enter its client ID
and client secret in HexDB. HexDB connects directly to Atlas, so you can
skip the local `npx` helper. Approve only `atlas-inspect-cluster` for the
intended cluster. Revoke temporary secrets in Atlas after testing.

For Neon, choose a [project-scoped key](https://neon.com/docs/manage/api-keys)
in your organization's **Settings → API keys**. The key has Editor access
to that project. HexDB uses the read-only MCP endpoint and approves only
`describe_project`. Revoke test keys in Neon when you finish.

The [Snowflake](docs/snowflake/README.md) and
[Databricks](docs/databricks/README.md) presets require a metadata function
on the provider. Both take a single `table_id` string and return JSON
with the same `table_id` and a `columns` array of names. Use a role limited
to the intended tables. Verify the deployed function and its grants before
approving the read. Discovery checks its interface and cannot inspect its body.

## 19. Security

### Authentication

Every API request needs credentials except:
- `GET /health` and `GET /ready`;
- `POST /auth/login`;
- `GET /openapi.json`;
- discovery documents: `GET /.well-known/agent-card.json` and `GET /.well-known/jwks.json` (with A2A on), and `GET /.well-known/oauth-protected-resource` (with OAuth on);
- the admin UI's static files;
- `POST /shutdown` with its token;
- the hex-to-hex `/lattice/*` endpoints, which use their own signatures.

Requests without credentials get 401, including requests to paths that don't exist.

**Sessions.**
- Created by `POST /auth/login` with `{"login", "password", "code"?, "new_password"?}`. `new_password` is needed (and only used) when the password works once: without it the answer is 403 `password_change_required`.
- The token is set as an `HttpOnly`, `SameSite=Strict` cookie (`Secure` over HTTPS), so page scripts can't read it. Scripts can ask for it with `"return_token": true` and send it as `Authorization: Bearer hxs.…`.
- Sessions last `security.session_hours` (12) and work on every hex of the lattice.
- `POST /auth/logout` revokes the session. `GET /auth/me` returns the signed-in user with their grants.

**API keys** (`hxk_…`) are for scripts, services and the CLI.
- Create them on the Account page or with `POST /auth/keys` (`{"name", "expires_in_days"}`). The key is shown once.
- A key acts with its user's current roles and doesn't use MFA.
- `GET /auth/keys` lists them; `DELETE /auth/keys/{id}` revokes one.

**OAuth access tokens** come from an OpenID Connect provider you already use (see [OAuth access tokens](#oauth-access-tokens)).

**Passwords.**
- At least 12 characters, not containing the login, not trivial.
- Hashed with Argon2id and never returned.
- `POST /auth/password` changes your own.

**Revocation.**
- Signing out revokes that session.
- Changing or resetting a password, or locking a user, signs that user out everywhere.
- Deleting a user ends their sessions and keys.
- The user record is read on every request, so role changes apply immediately. Live SSE streams re-check every 30 seconds.

**Brute force.**
- After `security.max_failed_logins` (5) failures for one login, or from one address, within `lockout_minutes` (15), sign-in is refused with 429. An IPv6 client is counted by its /64 (a home connection or a server gets a whole /64, so rotating addresses inside it doesn't reset the count); the same goes for sharing links and the AI chat's per-address limits. The count is shared across the lattice. Wrong answers to the password (and code) a signed-in user must give again (changing the password, setting up or turning off MFA, new backup codes, "Add a hex") count the same way, so a stolen session or API key can't be used to guess the password.
- Unknown logins take as long as wrong passwords and return the same message, so logins can't be enumerated.

### OAuth access tokens

HexDB can accept access tokens from an OpenID Connect provider, such as Microsoft Entra ID, Auth0, Okta, Keycloak or Google, so agents and services sign in the way the rest of your organization does instead of holding HexDB API keys. HexDB doesn't issue these tokens; it checks the provider's.

```bash
hexdb config set oauth.issuer "https://login.microsoftonline.com/<tenant-id>/v2.0"
hexdb config set oauth.audience "api://hexdb"
hexdb config set oauth.user_claim email      # the default
```

**At the provider:**
1. Register HexDB as an API (Entra: App registrations, *Expose an API*; Auth0: APIs, *Create API*). Its identifier or Application ID URI is `oauth.audience`, and the tenant's issuer URL is `oauth.issuer`.
2. Register each client that will call HexDB: a machine agent uses the client credentials flow (an app with a secret or certificate, granted access to the HexDB API); an app acting for a person uses the authorization code flow.
3. Decide which claim names the HexDB user (`oauth.user_claim`). A person's token can use `email` (in Entra, add `email` as an optional claim on access tokens; in Auth0, add it with an Action). A machine client's token has no email: use `sub` (or `azp` in Entra) and create a HexDB user whose login is that value, with the roles the client should have.

**What HexDB checks.** A bearer token that is a JWT is checked only when `oauth.issuer` and `oauth.audience` are set:
- The signature, with the provider's keys. They're found through `<issuer>/.well-known/openid-configuration`, cached for an hour, and fetched again (at most once a minute) for a key ID HexDB hasn't seen, so the provider's key rotation just works. If the provider can't be reached, the keys fetched earlier keep working. RS256, RS384, RS512, PS256, PS384, PS512, ES256, ES384 and EdDSA are accepted; `none` and shared-secret (HS*) tokens never are.
- `iss` is the provider's issuer, `aud` names `oauth.audience` (or, with `oauth.resource` set, the lattice's URL or its `/mcp` endpoint; see below), and the time is within `nbf` and `exp`, allowing a minute for clock differences.
- The `oauth.user_claim` claim equals an existing user's login or, failing that, email address, ignoring case. HexDB never creates users from tokens: unknown identities, and users whose address two accounts share, are refused, so administrators decide who gets in and with which roles.

**Then** the request runs as that user, on every endpoint (REST, GraphQL, SQL, MCP, A2A), exactly as with an API key: their roles, row filters and field masks apply, a locked user is refused, and `GET /auth/me` shows `"credential": {"kind": "oauth", "issuer", "subject"}`. A refused token gets the same 401 as a wrong API key; the server log says why (`OAuth token refused: ...`). The provider's discovery and key URLs must use HTTPS (plain HTTP only on `localhost`, for testing).

**Discovery for clients.** While OAuth is on, `GET /.well-known/oauth-protected-resource` (RFC 9728) names the provider, a 401 without credentials carries `WWW-Authenticate: Bearer realm="HexDB", resource_metadata="..."` pointing to it (as MCP clients expect), and the A2A agent card lists an `openIdConnectSecurityScheme` beside the bearer scheme.

**MCP clients that sign in with OAuth.** An MCP client that follows the MCP authorization spec (Claude Desktop and Claude Code among them) finds the provider on its own: a 401 from `/mcp` points to `/.well-known/oauth-protected-resource/mcp`, which describes the MCP endpoint itself. The client then asks the provider for a token for that endpoint, naming it as the resource (RFC 8707), so the token's `aud` is the endpoint's URL rather than an API identifier. Set `oauth.resource` to the lattice's public URL so HexDB accepts those:

```bash
hexdb config set oauth.resource "https://hexdb.example.com"
```

- Tokens whose `aud` is that URL, or that URL with `/mcp`, are accepted alongside `oauth.audience` (which may then be left empty). The metadata names that URL, and `/mcp`'s metadata names `https://hexdb.example.com/mcp`. Without `oauth.resource`, both use the address each request came in on, and only `oauth.audience` is accepted, since a request's own `Host` header can't vouch for a token.
- At the provider, register the API with the URL as its identifier (Auth0: an API whose identifier is `https://hexdb.example.com/mcp`; Okta and Keycloak: an audience or resource of that value). Microsoft Entra ID issues tokens for `api://` identifiers and ignores RFC 8707 resource indicators, so with Entra keep `oauth.audience` and configure the client with the scope of the HexDB API.
- Clients that register themselves (dynamic client registration, RFC 7591) need a provider that allows it; otherwise register the client at the provider and give the client its client ID. HexDB issues no tokens and registers no clients: it accepts the provider's tokens and maps them to existing users as above.

### Multi-factor authentication

HexDB supports time-based one-time passwords (TOTP, RFC 6238: HMAC-SHA1, 30-second steps, 6 digits), which every authenticator app supports, plus ten backup codes.

| Endpoint | Body | Does |
| --- | --- | --- |
| `GET /auth/mfa` | | Whether MFA is on, and how many backup codes are left |
| `POST /auth/mfa/setup` | `{"password"}` | A pending secret and an `otpauth://` URI (the Account page shows a QR code) |
| `POST /auth/mfa/enable` | `{"code"}` | Turns MFA on and returns ten backup codes, shown once |
| `POST /auth/mfa/disable` | `{"password", "code"}` | Turns it off |
| `POST /auth/mfa/backup-codes` | `{"password", "code"}` | New backup codes, replacing the old ones |

**Signing in with MFA.** Once MFA is on, a sign-in without a code fails with 401 `mfa_required`, and the UI asks for one. A current TOTP code or an unused backup code works.

**Codes.**
- A TOTP code is accepted for the current step and one step either side, for clock drift.
- No code is accepted twice, anywhere in the lattice: a sign-in on a replica has the Overseer record the code's time step first, and is refused if the step was used. If no Overseer answers, a sign-in with a code on a replica fails (try again shortly); backup codes are checked the same way.
- Backup codes are stored as Argon2 hashes and work once each.

**Recovery.** An administrator can turn MFA off for a user who lost their device (`PATCH /users/{user}` with `{"use_mfa": false}`, or the Users page).

### Authorization

A user holds role grants. Each grant names a role and the tessellations it applies to: names, `*` for all, or `stream:<name>` for streams.

```bash
curl -X POST http://localhost:7700/users -H "Content-Type: application/json" -d '{
  "login": "ada", "password": "correct horse battery", "email_address": "ada@example.com",
  "roles": [{ "name": "writer", "tessellations": ["orders", "customers"] }, { "name": "reader", "tessellations": ["*"] }] }'
```

A role is a set of permissions:

| Permission | Allows | Scoped to the grant's tessellations |
| --- | --- | --- |
| `read` | Get, list, query, count, aggregate, the change feed; consume streams | yes |
| `write` | Insert, replace, patch, delete; publish to streams | yes |
| `manage` | Delete tessellations; manage indexes, schemas and advice; configure streams | yes |
| `upload` | Files tessellations: upload files and new versions (including resumable uploads); create a files tessellation (with `write`) | yes |
| `delete` | Files tessellations: move files to the trash (from any route, including transactions and GraphQL), delete them from the trash, empty it | yes |
| `restore` | Files tessellations: restore files from the trash and earlier versions of files | yes |
| `status` | Server status, metrics, storage and lattice details | no |
| `logs` | The server log | no |
| `audit` | The audit trail | no |
| `plugins` | Plugins and their delivery state | no |
| `integrations` | Integration connections, rules and import jobs | no |
| `maintenance` | Flush, compact and back up | no |
| `ai` | Run prompts through the lattice's AI provider (`POST /ai/complete`), within its token budget | no |
| `chat` | Ask the AI chat about the data you can read (`POST /ai/chat`, the Ask page), within the chat limits | no |
| `share` | Make sharing links to files and folders you can read, for people without an account (see [Sharing links](#sharing-links)); not in any built-in role but `admin` | no |
| `detokenize` | Read the real values behind vault tokens (see [Tokenization](#tokenization)); not in any built-in role but `admin` | yes |
| `admin` | Everything: users, roles, settings, functions, schedules, joining hexes, shutdown | no |

Built-in roles:

| Role | Permissions |
| --- | --- |
| `admin` | `admin` |
| `reader` | `read` |
| `writer` | `read`, `write`, `upload`, `delete`, `restore` |
| `owner` | `read`, `write`, `manage`, `upload`, `delete`, `restore` |
| `operator` | `status`, `logs`, `plugins`, `maintenance` (including backups) |
| `auditor` | `status`, `audit` |
| `ai` | `ai`, `chat` (for plugins and scripts that use the lattice's AI provider, and the AI chat) |

Administrators create custom roles from any set of permissions:

```bash
curl -X POST http://localhost:7700/roles -H "Content-Type: application/json" \
  -d '{ "name": "analyst", "description": "Read data and see status", "permissions": ["read", "status"] }'
```

On files tessellations, `write` edits a file's name, folder, tags and description; adding, deleting and restoring files need `upload`, `delete` and `restore`. Before 1.6, `write` allowed all of it: on the first start of 1.6, custom roles that have `write` are given the three new permissions once, so they keep working; remove them from roles that shouldn't have them.

`GET /roles` lists the roles and the permissions a role can hold. A role still granted to someone can't be deleted; the error names who holds it. The last unlocked administrator can't be deleted, locked or demoted.

**Enforcement.**
- One middleware refuses every route outside the public list.
- Each handler checks the specific permission before looking anything up, so a 403 never reveals whether something exists.
- Lists (tessellations, changes, streams, GraphQL) include only what the caller can read.
- Transactions check each operation. GraphQL checks every resolver, including nested fields.
- Row filters and field masks apply at the engine's caller-facing reads and writes, for the request's caller (and for a schedule's or trigger's owner).
- A refused request (403) is recorded in the audit trail.

### Row filters and field masks

A role can be restricted per tessellation (or `*`, every tessellation it's granted on):

```bash
curl -X POST http://localhost:7700/roles -H "Content-Type: application/json" -d '{
  "name": "regional", "permissions": ["read", "write"],
  "restrictions": { "orders": { "filter": { "region": { "$user": "attributes.region" } }, "hide": ["cost", "margin"] } } }'

curl -X PATCH http://localhost:7700/users/ada -H "Content-Type: application/json" -d '{ "attributes": { "region": "EU" } }'
```

**The parts:**
- `filter` (the filter language) limits the documents the role can see and write. `{"$user": "login"}`, `{"$user": "id"}`, `{"$user": "email"}` and `{"$user": "attributes.<name>"}` stand for the caller's values. Users' attributes are set by administrators: a JSON object of up to 50 entries. A missing attribute makes the filter match nothing, never everything.
- `hide` lists fields (dotted paths) the role can't see or change. A path goes through arrays: `items.cost` hides `cost` in every element of `items`. Hiding a field hides everything inside it.
- `mask` lists fields the role sees masked, for card numbers, account numbers and other values a role needs to recognize but not read (PCI DSS requirement 3.4). Each field says how many characters stay: `show_first` (up to 6) and `show_last` (up to 4), both 0 by default. `{"card_number": {"show_last": 4}}` makes `4111111111111111` read as `************1111`. Strings and numbers keep their length; a value that would keep fewer than 4 characters masked is masked whole; objects, arrays and booleans read as `********`; null stays null. A field can't be both hidden and masked by one role.
- `folders` (files tessellations) limits the role to files in these folders and their subfolders, e.g. `["/inbox/", "/shared/2026/"]`: the same as a filter on `path`, and both must match when a role has both.

Restrictions belong to the role, so each of its permissions is narrowed the same way. To let someone upload only into one folder while reading everything, grant two roles:

```bash
curl -X POST http://localhost:7700/roles -H "Content-Type: application/json" -d '{
  "name": "inbox-uploader", "permissions": ["upload"], "restrictions": { "media": { "folders": ["/inbox/"] } } }'
curl -X PATCH http://localhost:7700/users/ada -H "Content-Type: application/json" -d '{
  "roles": [{ "name": "inbox-uploader", "tessellations": ["media"] }, { "name": "reader", "tessellations": ["media"] }] }'
```

**Combining grants.** When several of a user's grants allow an action on a tessellation:
- an unrestricted grant makes access unrestricted;
- otherwise the user sees the documents any of their filters allows;
- a grant's hidden and masked fields go with its filter. Each document is shown as the grants whose filters include it show it, so a grant for tenant B's documents never uncovers a field another grant hides in tenant A's;
- among those grants, a field is hidden only if every one hides it, or a field around it;
- a field every one of them hides or masks (itself or a field around it), and at least one masks, is masked, showing as many characters as the most revealing of those masks. So two roles that each show what the other hides (one hides `card`, the other `card.number`) never add up to `card.number` in the clear;
- filtering, sorting, grouping, aggregating, SQL columns and detokenizing span documents, so they treat a field as protected if it is protected in any document the user may see. When the grants' filters differ, a field one grant protects stays protected for these unless a grant for every document (or for exactly the same filter) shows it.

**Reads:**
- Queries, counts, aggregations, `GET /tessellations/{name}`, GraphQL, the change feed and functions only see matching documents. Other documents read as not found.
- Hidden fields are removed from every document returned, and masked fields are masked: in REST, GraphQL, SQL (where a masked column is a string), the change feed, functions and MCP.
- Filtering, sorting, grouping or aggregating on a hidden or masked field is refused with 403, so values can't be probed. So is `$text` unless the text index covers no such field.
- The query plan's `scanned` count reports only visible documents.
- Delete events in the change feed carry only the deleted document's ID, and a reader with a row filter sees a delete only if the deleted version was within the filter (HexDB checks the copy the delete put in the [trash](#the-trash-and-the-delete-history)). So deletes don't reveal that hidden documents existed. If that copy is gone (`storage.trash_days = 0`, or the entry was purged or restored), such a reader doesn't see the delete; readers without a row filter see every delete.

**Writes:**
- A document must match the filter before (replace, patch, delete) and after (every write) the change. Writes that would move a document out of reach are refused with 403.
- Writes can't set or remove hidden or masked fields, and a full replace keeps their stored values. A full replace may send a masked field back exactly as it was shown (`************1111`), so a document can be read, edited and written back; any other value for it is refused with 403. A replace that turns a masked field's parent into something other than an object is refused too, since it would drop the stored value.
- Update-by-filter only touches matching documents.
- An upsert whose key matches a document outside the filter fails with 409.

**Limits:**
- Managing a tessellation (indexes, schemas, deletion) needs an unrestricted grant.
- A stream can only be sourced from a tessellation the creator can read without restriction (a stream copies every change).
- Administrators are never restricted, and restrictions apply to user tessellations only.

**Masked fields in memory.** A field that any role masks usually holds something like a card or account number, so HexDB keeps its value sealed wherever documents stay in memory. That covers the hex's vertices (unflushed and recently read documents), the change feed's last 10,000 changes, a sliced replica's recent changes, idempotency records, and WAL records being written. A process memory dump shows ciphertext for these fields, not values.
- Sealing is AES-256-GCM under a key derived from the lattice key, so every hex can open values sealed on another, and they replicate and back up sealed. Each value is bound to its tessellation, document ID and field path, so it can't be moved elsewhere. Sealed values are stored that way in the WAL and SSTables too, on top of the storage encryption.
- Reading a document opens its sealed values for that request only, so filters, sorting, aggregation, SQL, GraphQL, MCP and administrators see real values, and masks apply per caller as above. The buffers that held a decrypted value are overwritten after use, and so are the hex's shards when a document is replaced or evicted. A document read by a request has the opened values at its sealed paths overwritten when the request is done with it. Copies made while building the response (the response JSON, the bytes sent) aren't reached, and neither are the keys, which stay in process memory, so a dump taken with `security.core_dumps = true` can still be decrypted.
- Documents of a tessellation with sealed fields aren't kept in the parsed-document cache, so reads of them parse and decrypt each time.
- Indexes hold a keyed token instead of a sealed value. Unique indexes still work, but the planner doesn't use an index that covers a sealed field, so filters and sorts on it scan the tessellation. Text indexes leave sealed fields out; `$text` searches that cover them scan as well.
- The sealed fields follow the roles: every path any role masks, per tessellation (`*` restrictions: every user tessellation). When a role's masks change, each hex reseals what it holds and rebuilds the affected indexes. Documents already on disk are sealed again as they're read into memory. Values sealed before a mask was removed stay readable and are written back as plain values with the document's next write.
- `/status` lists the sealed fields under `memory_protection.sealed_fields`.

**Core dumps.** A core dump holds the whole process memory, keys and open documents included. The server turns core dumps off at startup by setting `RLIMIT_CORE` to 0 (soft and hard limits) on Unix. The kernel honors that for core files, and dump handlers such as systemd-coredump and apport honor it for the crashing process. `/status` reports it as `memory_protection.core_dumps` (Unix; `null` elsewhere). `security.core_dumps = true` in `hexdb.toml` turns dumps back on, for debugging a crash. Windows writes full process dumps only when an administrator has configured Windows Error Reporting's LocalDumps for the server.

### Tokenization

A field marked `tokenize` in the tessellation's [schema](#13-schemas) never holds its real value. Writes replace the value with a token before the document reaches the WAL, memory, disk, replicas or backups, so card numbers, account numbers and national IDs aren't stored in documents at all.

```bash
curl -X POST http://localhost:7700/tessellations/accounts/schemas -H "Content-Type: application/json" -d '{
  "fields": {
    "card": { "type": "string", "tokenize": "vault" },
    "ssn":  { "type": "string", "tokenize": "one_way" }
  }
}'
curl -X POST http://localhost:7700/accounts -H "Content-Type: application/json" -d '{ "name": "Ada", "card": "4111111111111111", "ssn": "123-45-6789" }'
# stored: "card": "tok_q3v6...k2m_1111", "ssn": "tok_7hd2...xa_6789"
```

- **Tokens.** `tok_` followed by 26 lowercase base32 characters (a keyed BLAKE3 hash of the value under the lattice's tokenization key), then `_` and the value's last 4 characters when it has at least 10. Shorter values show nothing. Equal values give equal tokens across the lattice. The tokenization key is derived from the lattice key when the data is created, then kept in the catalog (and in backups) and shared with every hex that joins, so rotating `storage.encryption_key` or `network.lattice_secret` changes no token and lookups by value keep working.
- **Arrays.** A tokenized path goes through arrays: `cards.number` tokenizes `number` in every element of `cards`.
- **Lookups.** Filters comparing a tokenized field for equality (a plain value, `$eq`, `$ne`, `$in`, `$nin`) compare tokens. So `{"card": "4111111111111111"}` finds the document in REST, GraphQL and SQL (`WHERE card = ?`, also in joins, subqueries and expressions, where `=`, `<>`, `IN` and `IS [NOT] DISTINCT FROM` with a value compare tokens), and unique indexes work. Joining two tessellations on tokenized fields works too, since equal values give equal tokens. Ranges, prefixes, `$contains` and full-text search can't see values. Filtering by the token itself works too.
- **Writes.** Schema rules (`required`, `min_length`, `max_length`, ...) check the real value, before it's replaced. A token written back unchanged, as a document read and saved again carries it, is kept as it is, and length rules don't apply to it. A write's answer, a transaction's results and the stored answer of a request with an `Idempotency-Key` all show tokens, as stored, never the values sent.
- **One-way** tokens can't be turned back into the value by anyone, administrators included: use them for values you only need to match, such as de-duplicating customers by national ID.
- **Vault** tokens can. The value is kept in the `_vault` system tessellation, sealed with the lattice keys and bound to its token, written in the same commit as the document. Users with the `detokenize` permission on the tessellation read it back:

  ```bash
  curl -X POST http://localhost:7700/tessellations/accounts/detokenize -H "Content-Type: application/json" \
    -d '{ "tokens": ["tok_q3v6...k2m_1111"] }'
  # {"values": {"tok_q3v6...k2m_1111": "4111111111111111"}}
  ```

  It takes up to 1,000 tokens. A token that isn't a vault token of that tessellation (one-way, unknown, or another tessellation's) gives `null`. Each token opens only if the caller may read its field: a role that hides or masks a vault field (or a field around it) can't detokenize that field, even with the permission. With a row filter, a token opens only if a document the caller can read holds it at that field; any other token gives `null`, so a token copied from a hidden row reveals nothing. Each call is audited as `token.detokenize`, with how many tokens were asked for and found, never the values.
- **Adding it later.** A new schema version that tokenizes a field rewrites the existing documents in the background, like any schema migration (`GET /tessellations/{name}/schemas` shows the progress).
- **Vault cleanup.** Each tessellation has its own vault entry per token, shared by every document there with that value. Entries no document in their tessellation holds any more, in the tessellation or in its [trash](#the-trash-and-the-delete-history) (the documents were changed, deleted and purged from the trash or expired there, or the tessellation was dropped), are deleted with each compaction (`storage.compaction_frequency`, or `POST /compact`, whose answer includes `vault_tokens_deleted`). After that, the old token gives `null`.
- **Masks still apply.** A masked tokenized field shows its token masked, and tokenization can be combined with [sealed fields](#row-filters-and-field-masks).

### The audit trail

HexDB records security-relevant events as documents in the `_audit` system tessellation:

| Area | Actions |
| --- | --- |
| Accounts | `auth.*` (sign-in, failures, sign-out, password, MFA, API keys), `user.*`, `role.*` |
| Data structure | `tessellation.*`, `index.*`, `schema.*` (including `schema.rollback`) |
| Deletes | `data.delete.*` (by filter, folders, cascades, transactions), `data.restore`, `data.purge`; see [Deleting](#the-trash-and-the-delete-history) |
| Features | `stream.*`, `function.*`, `schedule.*`, `trigger.*` |
| Operations | `maintenance.*` (flush, compact, backup), `settings.update`, `server.shutdown`, `lattice.join_info` |
| Refusals | `access.denied`; the IP blocklist: `security.block`, `security.unblock` |

Each event holds the actor, the action, the target, the outcome, the client address and details. Passwords, tokens and keys are never recorded. Events expire after `security.audit_retention_days` (90; 0 keeps them forever). It can't be less than 30 days: `PUT /settings` refuses a lower value, and one in a configuration file is raised to 30 with a warning at start. Lowering it at all is recorded as `audit.retention_lowered`, emailed to administrators and sent to every alert channel, since it's how someone would make their tracks expire.

**Tamper evidence.** Every event the trail stores is linked to the one before it: it carries `chain`, `seq` (1, 2, 3... in the chain), `prev` (the previous event's hash) and `hash` (SHA-256 of the event's canonical JSON). A hex starts a new chain each time it starts storing events (at start, and after a role change such as a failover) with an `audit.chain_started` event that names the head of the chain before it. Deleting, editing or reordering an event, even directly in storage with the storage key, breaks the chain. `GET /audit/verify` (administrators) and `hexdb audit-verify` check every chain and report each problem: `changed` (an event no longer matches its hash, or its link to the one before), `missing` (sequence numbers absent, including a chain's newest events), `link` (a chain doesn't continue from where the next one says) and `fork` (two hexes stored events at once). The hex that stores events also verifies the trail every hour. A new problem is recorded as `audit.tampered`, emailed to administrators (the security review's recipients, when outbound email is set up) and sent to every alert channel, once. Events from before 2.7.2 aren't chained and are counted as `unchained`. Events missing from the start of a chain look the same as events that expired, unless events never expire.

**Write-once archive.** A copy of the trail outside the lattice, which no one can delete or change, not even someone who takes over every hex. Set `security.audit_archive.provider` (`aws`, recommended, `backblaze`, `wasabi`, `other`, or `none`), `endpoint`, `bucket`, `region`, `prefix` (default: the lattice's name), `access_key_id` and `secret_access_key` in the lattice configuration (Settings, Audit history has a picker with each provider's guide). Every 5 minutes the hex that stores events ships the new ones: `<prefix>/audit/<chain>/<first>-<last>.hxe` (sealed with the storage key) and `<prefix>/audit/<chain>/checkpoints/<seq>.json` (the chain, seq, hash and time in plaintext, signed with the lattice key, so the archive can be checked without the storage key).
- **The bucket** must have Object Lock in compliance mode, with a default retention at least as long as the audit retention (a year when events are kept forever): until it ends, no account can delete or replace an object, the bucket owner included. Most stores only allow Object Lock when a bucket is created. HexDB checks it before the first shipment and when you press Check under Settings, Audit history (`POST /audit/archive/check`, which also writes a small test object), and refuses a bucket without it.
- **The credentials** need only to put objects and read the bucket's Object Lock configuration. Without list, read or delete permissions, the lattice can't touch its own archive, and neither can anyone who controls it. What's been shipped is kept in `audit-archive.hxe` in the data directory.
- **Checking the trail against it.** `hexdb audit-verify --archive`, with read-only credentials in `HEXDB_ARCHIVE_ACCESS_KEY_ID` and `HEXDB_ARCHIVE_SECRET_ACCESS_KEY` (`POST /audit/archive/verify`, administrators; the credentials aren't kept), reads every archived event and checks it's still in the trail unchanged, or expired: `removed` and `changed` are raised like a broken chain. This also tells expiry from deletion at the start of a chain.
- **Status.** `GET /audit/archive` (administrators). Shipping that fails for 10 minutes is recorded as `audit.archive_failing`, emailed to administrators and sent to every alert channel; `audit.archive_recovered` when it works again. On a split lattice each hex ships its own events under `<prefix>/hex-<name>`.
- **HexDB Enterprise.** The archive is chosen when the lattice is created on hexdb.app (AWS S3 is preselected; None needs a confirmation), and the hosting service sets it with `POST /lattice/control/audit-archive` (its control token), which checks the bucket before saving. Change it later on Settings, Audit history.

**Where clients come from.** Each hex looks up client addresses in two local databases: a city database (country, region, city, and coordinates rounded to 0.1 degree, about 10 km) and an ASN database (the network: an ISP, a cloud provider, a VPN). Lookups never leave the hex, so no outside service sees the addresses. Audit events record the client's country (`country`: an ISO code such as `US`, or `local` for private and loopback addresses).
- **The databases.** By default each hex downloads DB-IP's free IP to City Lite and IP to ASN Lite databases (about 125 MB and 10 MB, in `<data>/geoip/`) at start, and again when they're a month old. They're memory-mapped, so they use the page cache rather than the hex's memory budget.
- **Without internet access**, or to use other files, set them in `hexdb.toml` (MaxMind GeoLite2 files work too):
  ```toml
  [geoip]
  update = false                                # don't download
  city_database = "/var/lib/hexdb/geo/city.mmdb"
  asn_database = "/var/lib/hexdb/geo/asn.mmdb"
  ```
  With `update = false` and no files, locations aren't looked up.
- IP geolocation by [DB-IP](https://db-ip.com), licensed under [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/).

**The access log.** Every sign-in (succeeded or failed), and each session's, API key's or OAuth token's first request of the day from a new address, is kept in the access log with:
- the address, its location (country, region, city, coordinates to about 10 km) and network (ISP, cloud provider or VPN, with its AS number);
- the browser as the request describes it: the User-Agent and what it says (browser, version, operating system, device: desktop, mobile, tablet, bot, or a program such as curl), the client hints browsers send when asked (HexDB asks with `Accept-CH`), `Accept-Language`, `Origin` and `Referer`;
- from the admin UI's sign-in: the browser's time zone, screen size, pixel ratio, languages, and whether cookies are on. No canvas, font or audio fingerprinting;
- the login, how it authenticated (with an API key, the key's name and ID), and why a sign-in failed.

The admin UI's **Sign-ins** page (administrators) shows the entries on a world map and in a table, filtered by login, outcome and period, with each login's first use of a country or network in the period marked. `GET /audit/access?login=&outcome=&country=&since=&until=&limit=&offset=` (administrators) returns them. Entries are kept `security.access_log_days` (30; 7 to 90, under Settings, Audit history). Addresses, locations and browser details are personal data: tell your users, and shorten the period if you need to. Entries are written like audit events (on the Overseer; on a split lattice, by each hex).

**The daily digest.** With `security.digest.enabled` (Settings, Alerts and reports, or `hexdb config set security.digest.enabled true`), the Overseer emails a plain-text summary of the last 24 hours every day at `security.digest.hour` (UTC, default 7) to `security.digest.recipients` (empty: every administrator with an email address). It needs outbound email (`email.smtp_url` and `email.from`). It has, in this order:
- the audit trail: whether the hash chain verifies, the archive's state (or a warning that there's none), tampering and retention events, and any long stretch without audit events;
- sign-ins and new addresses from browsers, by login, each with the address, place, network, browser and operating system, and the countries and networks a login used for the first time since the week before;
- programs and services, one line for each login, API key (told apart by ID when two share a name), program and network, with how often and from how many addresses, however many addresses a cloud service uses. The program is the name its `User-Agent` gives, so give your own services one (`billing-sync/1.2`) and an API key each;
- failed sign-ins by address, lockouts, password and MFA changes;
- administrative changes (users, roles, keys, configuration, settings, tessellations, indexes, schemas, plugins, functions, triggers, the blocklist, queues, shares);
- deletes and purges, by user;
- reads: the tessellations queried in the last day, with their query counts and slowest shapes (counts are since the hex started);
- the latest security review;
- your own tables, from the tessellation `security.digest.tables` names (none by default). Each document in it is a table, shown by title, with at most 10 tables of 50 rows and 8 columns:

  ```json
  { "title": "Signups", "columns": ["Plan", "Yesterday", "Total"], "rows": [["Free", 41, 1920], ["Pro", 3, 118]], "note": "Counts to 26 December." }
  ```

  Values are shown as plain text on one line. Whoever can write to that tessellation decides what the email says, and everyone who gets the email sees it. A tessellation that can't be read is mentioned in the digest, which is sent anyway. System tessellations and [split lattices](#partitioning) aren't supported.

"Send one now" on the card (`POST /audit/digest`, administrators) sends it at once. Each digest is audited as `security.digest`.

`access.denied` is recorded for signed-in callers refused with 403, up to 30 per user per minute. The 30th says the rest of that minute's denials aren't recorded (they're still in the request log at warn), so a caller can't fill the disk with refused requests.

```bash
curl "http://localhost:7700/audit?actor=ada&action=auth.&since=1760000000000&limit=100"
```

Filters: `actor`, `action` (a value ending in `.` matches that area), `target`, `outcome`, `since` and `until` (epoch milliseconds), `limit` and `offset`. Results are newest first and need the `audit` permission.

**Where events go.**
- Only the Overseer writes events. A replica forwards its events to the Overseer, signed, with a 2-second timeout, and keeps nothing itself. An event is lost if the Overseer is unreachable at that moment, though it's still in the replica's log.
- Every event is also logged at info under `hexdb::audit`.
- A stream plugin with `audit = true` can ship events elsewhere.

### IP blocklist

Administrators can refuse every request from an address or range, on every hex, before it's authenticated:

```bash
curl -X POST http://localhost:7700/blocklist -H "Content-Type: application/json"   -d '{ "address": "203.0.113.0/24", "note": "credential stuffing", "expires_in_hours": 24 }'
curl http://localhost:7700/blocklist                  # {"entries": [{"id", "address", "note", "created_by", "created_at", "expires_at"}]}
curl -X DELETE http://localhost:7700/blocklist/01J...
```

- An entry is an IPv4 or IPv6 address or a CIDR range. `expires_in_hours` is optional; without it the entry applies until it's removed. At most 10,000 entries.
- A blocked client gets 403 `blocked` with nothing else to learn. The address is the one [trusted proxies](#transport) resolve, so behind a proxy it's the real client's.
- `/health`, `/ready` and the hex-to-hex routes are never blocked, so a mistaken entry can't take a hex out of its load balancer or its lattice. An entry that covers your own address is refused, so you can't lock yourself out.
- Entries are documents in the `_blocklist` system tessellation: they replicate to every hex and apply there within a second; an expiring entry is a document with a TTL. Adding and removing are audited (`security.block`, `security.unblock`).
- The admin UI's Blocklist page (under Security) lists, adds and removes entries.

### AI security reviews

HexDB can have the lattice's AI provider read the audit trail for signs of attack or misuse, on a schedule, and tell administrators what it finds: by email, PagerDuty, SMS, chat (Slack, Microsoft Teams, Discord), or a signed webhook. It's off until an administrator turns it on, on the admin UI's **Security Reviews** page (under Security) or with the settings below.

```bash
hexdb config set email.smtp_url        # prompts: smtps://user:password@smtp.example.com:465
hexdb config set email.from "HexDB <hexdb@example.com>"
hexdb config set security.review.enabled true
hexdb config set security.review.interval_hours 6      # 1 to 24; 24 by default
```

- **What it reads.** HexDB sums up the audit trail since the last review itself: failed sign-ins by client address (with the logins tried) and by login (with the addresses), refused requests by user, addresses a user hadn't used in the week before, activity by hour (UTC), and the recent administrative and security-relevant events (users, roles, keys, configuration, deletes and purges, detokenization, the blocklist, functions and triggers). The AI gets that summary, at most 5,000 events' worth: counts, logins, addresses and actions, never documents.
- **Audit integrity and access.** The summary also says whether the audit trail's hash chain verifies, the write-once archive's state, the audit retention and any lowering of it, tampering events, and the longest stretch with no audit events at all; and, from the access log, sign-ins by country and each login's countries and networks it hadn't used in the week before. A broken chain, a failing archive, a lowered retention or an `audit.tampered` event makes the review at least high severity, with a finding added if the AI didn't report one: HexDB enforces that itself, it doesn't rely on the model.
- **What comes back.** A severity (none, low, medium or high), a short summary, and findings, each with its evidence and what to do. The overall severity is at least that of the worst finding. Treat it as a lead, not a verdict: check the evidence in the audit trail before acting.
- **Who's told.** A review of `security.review.notify_severity` or worse (medium by default; low or high also) is emailed to `security.review.recipients` (addresses separated by commas), or, if that's empty, to every administrator with an email address, and sent to every [alert channel](#alert-channels) that's set up. Every review, quiet or not, is kept for 90 days and listed on the AI security reviews page, with whom it was emailed to, what each channel did, and why anything wasn't sent. Each is audited as `security.review`.
- **Where it runs.** On the lattice's [Oracle](#the-oracle) when one is live (the audit trail replicates to it, and it sends the finished review to the Overseer to keep), otherwise on the Overseer. Usage counts as the `security.review` feature, within `ai.monthly_token_budget`; a review takes a few thousand tokens.
- **By hand.** **Review now** on the page, or `POST /security/reviews`, reviews the last `security.review.interval_hours` at once and returns the review; `GET /security/reviews` lists them (administrators).

**Outbound email.** `email.smtp_url` names the SMTP server with its credentials; it's a secret, so it's write-only. `smtps://` uses TLS from the start (usually port 465); `smtp://host:587?tls=required` upgrades with STARTTLS; plain `smtp://` sends unencrypted and is only for a relay on the same machine or network. Any provider with SMTP works (Amazon SES, Postmark, Resend, SendGrid, Microsoft 365, Gmail with an app password). `email.from` is the sender. **Send me a test email** under Settings, Email, or `POST /security/email-test` (`{"to"?}`, your own address by default), checks the settings; errors never show the URL.

#### Alert channels

Besides email, flagged reviews can go to any of these, each set up under Settings, Alerts and reports or with `hexdb config set`. Credentials are secrets: write-only, and never shown in errors. The hex that ran the review sends to each channel in turn (15 seconds each); one that fails doesn't stop the others, and the review records what each did.

| Channel | Settings | What arrives |
|---|---|---|
| PagerDuty | `alerts.pagerduty.routing_key` (secret): an Events API v2 integration key | An incident: high is `critical`, medium `warning`, low `info`; deduplicated per review, with a link to the page |
| SMS (Twilio) | `alerts.twilio.account_sid`, `alerts.twilio.auth_token` (secret), `alerts.twilio.from` (a Twilio number or messaging service SID), `alerts.twilio.to` (numbers in international format, separated by commas) | A text of at most 300 characters to each number: severity, summary, link |
| Chat | `alerts.chat.webhook_urls` (secret): one or more incoming webhook URLs, separated by spaces or lines | The summary and findings, in the format the URL's host expects: Slack; Microsoft Teams (a Workflows webhook, or an older connector URL on `webhook.office.com`) as an Adaptive Card; Discord (mentions disabled). Any other host gets Slack's format, which Mattermost and Rocket.Chat accept |
| Webhook | `alerts.webhook.url`, `alerts.webhook.signing_secret` (secret, optional) | A JSON POST: `event` (`security.review`, or `alert.test`), `lattice`, `hex`, `severity`, `title`, `text`, `link` and the whole `review` |

Links point at `<oauth.resource>/ui/security-reviews` when `oauth.resource` names the lattice's public URL; without it, alerts carry no link.

**Verifying the webhook.** With a signing secret, each request has `X-HexDB-Timestamp` (Unix seconds) and `X-HexDB-Signature: sha256=<hex>`, the HMAC-SHA256 of the timestamp, a dot, and the raw body, keyed with the secret. Compute it over the bytes received (before parsing), compare in constant time, and refuse old timestamps (say, more than five minutes) to stop replays:

```js
import { createHmac, timingSafeEqual } from "node:crypto"
const expected = "sha256=" + createHmac("sha256", secret).update(`${timestamp}.${rawBody}`).digest("hex")
const ok = expected.length === signature.length && timingSafeEqual(Buffer.from(expected), Buffer.from(signature))
```

**Send a test alert** on the page, or `POST /security/alert-test` (`{"channel"?}`: `pagerduty`, `sms`, `chat` or `webhook`; every channel set up by default), sends a low-severity test and answers with what each channel did (`{"deliveries": [{"channel", "ok", "error"?}]}`); it's audited as `alert.test`. `GET /security/reviews` lists the channels set up in `alert_channels`.

### Browsers

- Cookie-authenticated changes must come from the same origin (CSRF protection), and cross-site sign-in is refused.
- Responses carry `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`, and a Content Security Policy. The admin UI loads nothing from other origins.
- API responses are `Cache-Control: no-store` (file content and thumbnails are `private` and revalidated with their ETag).
- Stored files are served `inline` only for images (not SVG), audio, video, PDF and plain text, and otherwise as attachments; with `nosniff` and `default-src 'none'`, a stored HTML or SVG file can't run scripts.
- Other sites can't read responses unless their origin is listed in `cors.allowed_origins` (below).

### Cross-origin requests (CORS)

By default HexDB sends no CORS headers, so a page on another origin can't read its responses. To let your own web app call the API from the browser, list its origin in the lattice configuration:

```bash
hexdb config set cors.allowed_origins "https://app.example.com, http://localhost:5173"
```

- Each origin is `scheme://host[:port]` with no path; values are normalized as browsers send them (lowercase, no default port) and checked when saved. `*` allows every origin and can't be combined with others.
- A listed origin gets `Access-Control-Allow-Origin` with its own value (and `Vary: Origin`); with `*`, the literal `*`. Responses also expose `ETag`, `Location`, `Retry-After`, `Content-Disposition`, `Content-Range`, `Last-Modified`, `Idempotent-Replayed`, `Upload-Offset` and the `X-HexDB-*` headers to the page.
- Preflights (`OPTIONS` with `Access-Control-Request-Method`) are answered before authentication: 204 with the allowed methods (`GET`, `HEAD`, `POST`, `PUT`, `PATCH`, `DELETE`), the requested headers, and `Access-Control-Max-Age: 600`. From an origin that isn't allowed, they get 403 `cross_origin`.
- Credentials are never allowed across origins (no `Access-Control-Allow-Credentials`), so the visitor's session cookie can't be used by another site, and cookie-authenticated changes still have to come from HexDB's own pages. A cross-origin app sends an API key or a session token as `Authorization: Bearer <token>`. An origin listed by name (not through `*`) may also call `POST /auth/login` with `"return_token": true` to sign a user in and get a token.
- The setting is lattice-wide and takes effect on every hex within a second; change it under Settings, Apps and connections too.

### Transport

Set `[tls] cert_file` and `key_file` (PEM) to serve HTTPS (HTTP/1.1 and HTTP/2 via ALPN). With TLS:
- HSTS is sent;
- the session cookie is `Secure`;
- hexes replicate over HTTPS, trusting `tls.ca_file` for private CAs.

Without TLS, HexDB warns when it listens on a non-loopback address.

Outgoing HTTPS (other hexes, AI providers, storage and import plugins, webhooks) trusts the operating system's certificate store, plus `tls.ca_file`. On Linux that's the `ca-certificates` package, which the Debian package depends on and the Docker image includes.

Behind a reverse proxy, list the proxy in `network.trusted_proxies` (IPs or CIDR ranges). The client address is then taken from `X-Forwarded-For`: the right-most address that isn't a trusted proxy. Otherwise the TCP peer is the client. On Fly.io, HexDB also uses Fly's `Fly-Client-IP` header, which is set by Fly Proxy and identifies the original browser rather than the Fly or upstream network address. The client address is what sign-in throttling, connection limits and the audit trail use. When a trusted proxy terminates TLS and sends `X-Forwarded-Proto: https`, HexDB marks the session cookie `Secure` and sends HSTS, as it does with its own TLS. A trusted proxy that serves HexDB under another host name sends `X-Forwarded-Host`, and the same-origin checks (the cookie CSRF protection, CORS, live streams) accept a browser's `Origin` matching it; from anyone else the header is ignored.

### Encryption at rest

All data and metadata on disk is encrypted with AES-256-GCM using `storage.encryption_key`.

| File | Format |
| --- | --- |
| WAL records | `[length][nonce][ciphertext]`, the record compressed with Zstandard first |
| SSTable bodies | Each authenticated with its document ID and sequence number, so bodies can't be swapped between entries |
| SSTable indexes | In chunks of 64 records, each authenticated with its chunk number |
| File chunks | Each encrypted before it's split into fragments, authenticated with its chunk ID and flags; the fragments' headers (chunk ID, lengths, key ID, fragment hash) are plaintext |
| Catalog, settings, metrics history, index snapshots | Sealed files: `HXE1` magic, key ID, nonce and ciphertext, authenticated with the file name so files can't be swapped |

Only SSTable headers (format, counts, offsets, key ID) are plaintext. Every nonce is random (96 bits). Documents in memory aren't encrypted.

**Rotating the key:**

1. Set a new `storage.encryption_key` and move the old one to `storage.previous_encryption_keys`.
2. Restart. Old data stays readable, and everything new uses the new key.
3. Compaction (scheduled, or `POST /compact`) rewrites SSTables and re-encrypts file chunks, and every sealed file is rewritten on its next save.
4. When `/status` shows `storage.sstable_files_on_old_keys: 0` and `storage.files.chunks_on_old_keys: 0`, remove the old key.

A server whose data needs a key that isn't configured refuses to start, rather than discard anything. The error names the setting to fix.

### Customer-managed keys

Instead of keeping `storage.encryption_key` in the configuration, a lattice can keep its storage key only **wrapped** by a key-encryption key in its owner's AWS KMS or Azure Key Vault. Whoever holds the configuration then can't read the data without the key service, and disabling the key there cuts every hex off from it.

```toml
[storage.key]
provider = "aws_kms"          # or "azure_key_vault"
key_id = "arn:aws:kms:us-east-1:111122223333:key/1234abcd-..."   # or https://<vault>.vault.azure.net/keys/<name>/<version>
wrapped = "base64:..."        # from hexdb keys new (or wrap)
check_minutes = 15            # how often a running hex asks again; 0: only at start
```

- **Credentials** come from where the hex runs (see "Cloud workload identity" below): an IAM role or a managed identity, or keys in the environment (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`; `AZURE_TENANT_ID`, `AZURE_CLIENT_ID`, `AZURE_CLIENT_SECRET`). The region comes from the key's ARN, or `AWS_REGION`. AWS needs `kms:Encrypt` and `kms:Decrypt` on the key; Azure needs the Key Vault Crypto User role (or the `wrapKey` and `unwrapKey` permissions). Azure keys are RSA, used with RSA-OAEP-256. Failing to get credentials is never taken as a revoked key: the hex keeps retrying and isn't fenced.

#### Cloud workload identity

On AWS and Azure, a hex can use the identity of the machine or pod it runs on instead of long-lived keys. HexDB looks for credentials in the order the cloud providers' own SDKs do, and keeps temporary ones until five minutes before they expire.

- **AWS** (KMS, and S3 for point-in-time restore and the audit archive): `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`; then a web identity token (`AWS_WEB_IDENTITY_TOKEN_FILE` and `AWS_ROLE_ARN`, set by EKS for IAM roles for service accounts) exchanged with STS; then the container credentials endpoint (ECS task roles, EKS Pod Identity); then the EC2 instance profile through IMDSv2 (`AWS_EC2_METADATA_DISABLED=true` skips it).
- **Azure** (Key Vault): `AZURE_CLIENT_SECRET` with `AZURE_TENANT_ID` and `AZURE_CLIENT_ID`; then a federated token (`AZURE_FEDERATED_TOKEN_FILE`, set by AKS workload identity); then the managed identity endpoint of App Service and Container Apps (`IDENTITY_ENDPOINT`); then the VM's managed identity. `AZURE_CLIENT_ID` picks a user-assigned identity.
- **S3 stores**: leave `access_key_id` and `secret_access_key` empty (in `backup.continuous.*` or `security.audit_archive.*`) and the hex signs with its AWS identity. This works with AWS S3 endpoints (`https://*.amazonaws.com`) only; other stores need keys. Give the role the same limits you would give keys: for the audit archive, `s3:PutObject` and `s3:GetBucketObjectLockConfiguration` only. `hexdb restore` does the same when no `HEXDB_S3_*` or `AWS_*` keys are set.
- **At start** the hex asks the key service to unwrap the storage key and keeps it in memory only; nothing on disk changes format. If the key service can't be reached, the hex tries again for up to a minute. If it refuses (the key is disabled or deleted, or the credentials lost permission), the hex doesn't start, and says why. `storage.encryption_key` must be empty: it's one or the other. The unwrap is audited as `storage.key_unwrapped`; CloudTrail or Azure Monitor records it too.
- **While running** the hex asks again every `check_minutes`. On a refusal the hex at once refuses every request (503 `key_refused`), without handing its Overseer role to another hex. Then, at the same time and for at most 15 seconds, it records `storage.key_revoked` in the audit log and alerts administrators on every alert channel (critical), and stops gracefully, writing out what it holds. It won't start again until the key is usable. A key service that can't be reached is only a warning in the log: an outage there doesn't take the lattice down.
- **Joining hexes.** The Dashboard's "Add a hex" snippet and `hexdb lattice spawn` give a new hex the same wrapped key (`[storage.key]`), also on a lattice with a `network.lattice_secret`, so revoking the key covers every hex. Set `storage.require_managed_key = true` on every hex to make that a rule: each hex says which managed key it keeps its data under in every sync request, and a hex is sent no data (403 `managed_key_required`) unless it's this lattice's key. A hex with the setting and no `[storage.key]` doesn't start.
- **In a lattice** every hex shares the storage key, so every hex has the same `[storage.key]` and credentials. "Add a hex" and `hexdb lattice spawn` hand out the wrapped key, never the unwrapped one. Revoking the key stops every hex within `check_minutes`.

**Commands** (credentials from the same environment variables):

- `hexdb keys new --provider aws_kms --key-id <ARN>` makes a new random storage key, wraps it and prints the `[storage.key]` section. For a new lattice, or for rotating the storage key (put the old one in `previous_encryption_keys`, as below).
- `hexdb keys wrap --provider ... --key-id ...` wraps the configuration's current plain `storage.encryption_key`, to move an existing lattice to a customer-managed key. Add the section to every hex, remove the plain key, and restart them.
- `hexdb keys rewrap --key-id <new>` unwraps the storage key with the current KMS key and wraps it with another one (or a new Key Vault key version), printing the new section. No data is rewritten. AWS's automatic key rotation needs nothing: old wraps keep working.
- `hexdb keys check` asks the key service to unwrap once and prints the storage key's ID (as `/status` and the sealed files show it), never the key.

A previous key can be wrapped too: an entry `"wrapped:<provider>:<key_id>:base64:..."` in `storage.previous_encryption_keys` is unwrapped at start the same way. Commands that read a data folder or shipped backups (`hexdb restore`, `hexdb lattice spawn`) unwrap as the server does.

### Between hexes

Hexes authenticate each other with the lattice key: `network.lattice_secret`, or, when that's empty, a key derived from `storage.encryption_key`. The key is never sent.

- **Discovery** is a mutual challenge-response. The prober sends a hello with a timestamp, a nonce and a MAC. The responder answers only a fresh (within 60 seconds), never-seen, valid hello, with an identity MAC bound to the prober's nonce. Strangers learn nothing, and a replayed or forged reply can't impersonate an Overseer.
- **Replication and other `/lattice/*` requests** carry `X-HexDB-Lattice-Signature`: a timestamp, a nonce, and a MAC over the method, path, query and body hash. Each is valid for 60 seconds and once. User sessions and API keys are never accepted there.
- **Their answers** carry `X-HexDB-Lattice-Response`: a MAC over the request's signature, the status and the body hash. A replica checks it before using a snapshot page, a change batch or a chunk, so data changed in transit (on a link without TLS) is refused, and an answer can't be replayed onto another request. Hexes from 2.0 announce this in their (authenticated) discovery identity and must sign; unsigned answers are accepted only from an older hex during an upgrade.
- File chunks and the content key are sent sealed with AES-256-GCM under a transfer key derived from the lattice key, so they stay secret without TLS. Documents in snapshots and change batches are authenticated but not encrypted: use TLS between hexes on networks you don't control. The Overseer signs its JSON answers to the writes and reads a replica forwards for a client (2.4.4 and later) the same way, and the replica refuses one that doesn't verify with 502 instead of passing it on; an Overseer handing its role over that passes a request on signs the answer for the replica that sent it. Forwarded downloads and live streams are passed through as they come, so they rely on TLS between hexes too.
- MACs are keyed BLAKE3 with keys derived from the lattice key, compared in constant time.
- Session tokens are signed with a key derived from the lattice key, which is why a session works on every hex.

**Rotating the lattice secret** without downtime:

1. On each hex in turn, set the new `lattice_secret` and add the old one to `network.previous_lattice_secrets`. Use the word `derived` for the key derived from the storage key, when moving from no secret to an explicit one. Restart that hex.
2. Hexes sign with the current key and accept any listed key. A hex whose request isn't accepted retries with its previous keys, so mixed hexes keep talking.
3. Once every hex has the new secret, remove `previous_lattice_secrets`. An API key is re-hashed with the new key the first time it's used after step 2, on any hex: the Overseer stores the new hash itself, and a replica asks the Overseer to (which it does only once it has the new secret too). If no Overseer answers (one is restarting), the replica asks again the next time the key is used. The hex that stores a new hash logs `Re-hashed API key '<name>' with the current lattice secret`. A key not re-hashed between steps 2 and 3 stops working when the old secret is removed. Before step 3, list every key as an administrator (`GET /auth/keys?all=true`): each shows `current_secret`, `false` for a key still on the old secret (use it once, anywhere, to move it) and `null` for a key from before 2.5.9 not used on the Overseer since. Sessions signed with an old key end when it's removed.

### Local files

- `hexdb.pid` (the shutdown token) and `initial-admin-password.txt` are readable by the owner only: mode 0600 on Unix, and on Windows inherited permissions are removed, leaving the current user and SYSTEM.
- Secrets belong in `hexdb.local.toml` or environment variables, never in a committed `hexdb.toml`.
- `GET /settings` hides secrets in the effective configuration.
- Uploaded files are parsed in a sandboxed worker process that has no keys, no store and (on Linux and Windows) no file or network access; see [the parser sandbox](#metadata-extraction).
- Process plugins run in a sandbox (Landlock and seccomp on Linux, an AppContainer on Windows). They can't read HexDB's data, config or TLS key, and get only the network and folders their manifest declares; see [Isolation](#isolation). On a Linux kernel without Landlock, and on macOS, file access isn't confined: `GET /plugins` and the startup log say so, and `plugins.require_full_sandbox = true` refuses to run plugins there.
- Script functions run with a session of the caller that ends with the run (however it ends), in a private temporary folder, and with every process they start stopped with them; see [Scripts](#scripts).
- Webhooks the server calls for users (stream destinations, A2A push notifications) must resolve to public addresses unless an administrator allows private networks (`streams.private_networks`, `a2a.push_private_networks`), and their credentials are never shown back through the API.

### Configuration, AI and storage

- **Secrets** in the [lattice configuration](#lattice-configuration) are sealed with the lattice transfer key, bound to their setting name. They're never returned, logged or written to the audit trail; reads show a keyed fingerprint. Every hex holds them decrypted in memory to use them. A change sent to a replica is forwarded to the Overseer like any write, so without TLS between hexes it crosses the network in the clear (see Transport).
- **Who can change what.** The configuration, its history and rollback, AI usage and estimates, tagging existing files and the storage test are for administrators. `POST /ai/complete` needs the `ai` permission and draws on the lattice's monthly budget, which caps what a holder can spend. The chat needs the `chat` permission and stays within its own limits per user and per client address (see [The AI chat](#the-ai-chat)); its lookups run as the asking user. The MCP server and the chat only read: there is no tool that writes.
- **What leaves the hex.** AI calls send what `ai.tagging.send` allows to the configured provider at the configured URL; an `http://` URL (fine for a local model server) sends the key unencrypted. AI base URLs can't name the well-known cloud metadata services (169.254.169.254, `metadata.google.internal`, ...); a host name that resolves to one isn't caught.
- **Field masks.** Fields any role hides or masks in a files tessellation are left out of what AI tagging sends, so an AI description can't reveal them to that role. Images are sent as they are when `thumbnail` or `image` is allowed.
- **Prompt injection.** A file's contents can try to steer its own AI tags and description; the instructions tell the model to treat them as data, and the AI only writes the `ai` field of that file. Treat AI tags as suggestions, not trusted labels.

## 20. Lattices and replication

### Discovery and election

Every hex runs a TCP discovery listener (`network.discovery_endpoint`, default port 7702). A hex that can't open it (another program has the port) stops at startup with `Failed to bind the discovery endpoint`, as it does for the API port, since an unreachable hex can't replicate, vote or fail over. Every `discovery_interval_seconds` (5), it probes:
- the seed addresses in `network.peers` (other hexes' discovery endpoints);
- the local ports 7702-7709, unless `scan_local_ports = false`;
- with `network.multicast = true`, the hexes that announce themselves on the local network (see below);
- hexes it learned of (2.3.3 and later): any hex that probes it, and the hexes each peer sees.

A hex that probes another tells it its own discovery address, and each hex's answer lists the hexes it sees. So one seed address is enough: a new hex that lists any one member finds the rest, and every member finds it, without changing their `peers`. A learned address is dropped once no hex has mentioned it for 30 rounds, and a hex keeps at most 64. Only hexes holding the lattice key can be learned. Hexes before 2.3.3 still see only the hexes in their own `peers`.

A peer given by name is probed at every address the name resolves to, so one name can stand for a group of hexes: Fly.io's `<app>.internal`, a Kubernetes headless service, or round-robin DNS.

**Multicast on a LAN.** With `network.multicast = true`, hexes on the same local network find each other with no `peers` at all:
- Every discovery round, each hex announces its discovery address to a multicast group (`network.multicast_group`, `239.255.70.2:7702` by default: UDP, administratively scoped, one router hop at most).
- A starting hex asks the group first, and the others answer at once, so it joins without waiting for their next round. That adds up to 1.5 seconds to its start.
- An announcement only says where to probe. The hex is probed with the usual authenticated handshake before it counts, like any learned address. Announcements are signed with a key derived from the lattice key and expire after a minute, so other lattices' announcements and replays are ignored.
- A hex whose discovery endpoint binds `0.0.0.0` is reached at the address its announcement came from. Set `advertise_host` if that address isn't the right one.
- Cloud networks (Fly.io, most VPCs) don't carry multicast; use `peers` there. Every hex in a lattice needs the same group.

Probes run concurrently with a 3-second timeout. A peer that doesn't answer three consecutive rounds is "lost", and it's forgotten after 30. But while another hex that answered this round still sees it, it isn't lost yet: a hex cut off from the Overseer on its own (a starved CPU, a broken link) can't elect itself and split the lattice. When the Overseer really is gone, the other hexes stop seeing it within a round, so a replica takes over in about 15 to 20 seconds with the default interval. A round that starts well after it was due (this hex was short of CPU) counts against no one, since the peers may simply not have been asked in time; the log says so.

Discovery is answered from a thread of its own, with the hex's identity as of its last round, so a hex busy enough to be slow (a throttled cloud CPU, a burst of catch-up work) keeps answering its lattice instead of being voted out. It stops answering only if the rest of the hex hasn't run for a minute, which means it's stuck, not busy.

Every hex runs the same election over the same view, so they agree without a consensus round:

1. Candidates are live hexes whose `identity.role` is `auto` or `overseer`.
2. A hex that is already Overseer keeps the role while it's alive, whatever the others prefer, so leadership doesn't flap when a larger hex joins and no hex takes the role without the writes the sitting Overseer accepted. If two claim it (after a partition heals), one that prefers `overseer` wins, then the better-ranked one.
3. When no Overseer is present, candidates with the newest applied history generation take priority. In a split lattice, each partition advances its generation when a replica takes over from another history. Replicas save the generation with the data and its replication position. Within a generation, the hexes furthest along the most common history are eligible, with a completed copy preferred at the same position. Sequence numbers from different histories cannot be compared. Among eligible hexes, those that prefer `overseer` come first. In a sliced lattice, the one holding the most slices wins. RAM, disk and ID break any remaining ties.
4. Every other hex is a Harvester, or a Replicant or [Oracle](#the-oracle) if it prefers that. `harvester`, `replicant` and `oracle` hexes never lead.

On a split lattice (see [Partitioning](#partitioning)), the candidate also needs a majority of the hexes assigned to its partition, including its own vote. Each hex votes for one candidate at a time. It refuses while it leads or sees another leader, when it has applied a newer generation, or when it is further along the same history than the candidate. With two hexes the survivor cannot win a majority. Use at least three hexes for automatic failover.

**A hex that prefers to lead gets the role back by handover.** When a hex with `identity.role = "overseer"` comes back while another hex leads (it was away, or handed over when it stopped), it follows like any replica. Once it has every change, the sitting Overseer hands the role to it, the same way an Overseer hands over before stopping (writes are held for a moment; one caught mid-commit gets 503 with a retry hint), and carries on as a replica. If the handover can't finish, the sitting Overseer keeps the role and tries again five minutes later.

**Hexes started together.** A starting hex probes its peers before it opens its storage, and the others may not be listening yet: a new lattice, or one restarted whole, would otherwise start with every hex as Overseer until the next round. So a hex with `network.peers` set that finds no one looks once more after its storage is open and its own listener answers. Of two hexes started together, the one that looks later finds the other. When both claim the role, the one whose discovery listener started first keeps it, measured to the nanosecond (the hex ID decides only against hexes that report milliseconds), so every hex settles on the same one. A hex started alone takes one extra probe round (at most 3 seconds) before it serves.

A restarting hex reports its saved history before answering discovery probes. A returning Overseer that missed a change of leadership can catch up from the new Overseer. Upgrade all members of a partition to use generation checks. Earlier versions do not track generations and their histories initially count as generation zero.

**Background work runs at a lower priority.** Flushing, compaction, TTL sweeps, file extraction and AI tagging, copying file content between hexes, scrubbing, vertex checks, and serving catch-up copies (snapshots, slice snapshots, file chunks) to other hexes run on a pool of their own at a lower operating-system priority (nice 10 on Linux, below normal on Windows). On a throttled CPU, requests, `/health`, discovery and the change feed go first; the background work still gets about a tenth of a busy CPU and all of an idle one.

### Replication

The Overseer keeps all the data. With two or more replicas, they share it in slices by default instead of each keeping a full copy (see [Slicing](#slicing)). A replica:

1. **Full sync.** It reads a consistent snapshot from the Overseer: its sequence number S, its tessellations and index definitions, then every document with its version, page by page. Local data the Overseer doesn't have is removed.
2. **Streaming.** It follows the Overseer's change feed after S with long polls, applying each batch atomically together with its replication cursor, so a crash can't leave data and cursor out of step. A batch never ends inside a commit, so a replica shows a transaction whole or not at all. A change older than the snapshot's version of a document is skipped, so changes made during the snapshot apply exactly once.

**Resuming.**
- The cursor names the Overseer's history ID, kept in its catalog, and a position in it.
- After an Overseer restart the history is the same, so replicas resume from their cursor, reading older changes from the Overseer's change history if needed.
- A new Overseer (after a failover or a handover) starts a history of its own, but records where it took the old one over. A replica at exactly that position in the old history holds the same data, so it continues from there without copying anything: after a handover every replica does, and after a failover on a quiet lattice usually all of them. A replica at another position takes a full sync.

**Schemas, indexes and tessellations.** Replicas copy these definitions from the Overseer's catalog. Each change-feed response carries a fingerprint of the catalog, and a replica re-reads the catalog as soon as the fingerprint changes. A new schema version or index is therefore on every hex within one poll (a few seconds), and a replica that takes over as Overseer enforces the same schemas. A periodic check every 15 seconds backs this up.

**Progress.** Each poll for changes after N acknowledges N, which gives the Overseer each replica's exact position. `/status` shows each replica's lag two ways (`network.lattice.hexes[].lag` and `lag_ms`, and `replication.lag` and `lag_ms` on a replica itself): in changes (writes it hasn't applied yet), and in time (since 2.3.3), the age of the oldest of those changes, 0 when it's caught up. The Overseer measures both exactly; other hexes show what each replica reported in the last discovery round. The dashboard's lattice card shows "7 ms behind (12 changes)", or "in sync". Time lag is measured against the Overseer's clock, so it's as accurate as the hexes' clocks agree; a replica's own figure while an older Overseer leads is an upper bound.

**Reads and writes.** Replicas serve reads. A write sent to a replica is forwarded to the Overseer (`replication.forward_writes`, default true), signed with the lattice key, and the response carries `X-HexDB-Forwarded-To`. While the Overseer restarts (an upgrade, say) or an election is under way, a replica holds the write for up to 30 seconds and passes it on as soon as an Overseer answers, instead of failing it; a connection the Overseer refused is tried again then, since it never reached it, so no write runs twice. A document write or transaction is also sent again after an error that leaves open whether the Overseer got it (such as a connection the stopping Overseer closed): the replica gives it an idempotency key (`hexdb-forwarded-...`, kept for two minutes) unless the client sent one, so the Overseer answers a repeat with the first result instead of writing twice. The writes wait; none fail. With forwarding off, the write fails with 421 `read_only_replica`, naming the Overseer. Requests about the hex itself stay on the hex they're sent to: `PUT /settings` (its runtime settings), `POST /backup?scope=hex`, `/scrub`, `/flush`, `/compact` and `/shutdown`. A lattice backup (`POST /backup`) stays on a hex that holds the whole lattice and goes to the Overseer from any other.

### Restarts and upgrades

Stopping a hex gracefully (SIGTERM, Ctrl+C, `hexdb stop`, the Windows service) fails no write and copies no data:

- **A replica** just stops, and catches up from where it was when it's back.
- **The Overseer, with replicas keeping full copies** (`slicing = false`), hands its role to a caught-up replica first: it stops taking writes (they're held, not refused), waits until every replica has everything, steps aside, and every hex re-elects at once. The new Overseer continues its history, so the replicas and the old Overseer, when it's back, carry on without a full sync. It takes a second or two; after 20 seconds the hex stops anyway.
- **The Overseer of a sliced lattice** (the default) keeps its role across the restart: a new Overseer would first have to collect every slice it doesn't keep. Replicas hold writes until it's back, up to 30 seconds, and it's elected again since a sitting Overseer keeps the role.

To upgrade a lattice, restart one hex at a time, the replicas first and the Overseer last, each once the one before is back. Give a stopping hex time to hand over and flush: on Fly.io set `kill_timeout = "60s"` (the default kills it after 5 seconds); the Helm chart gives pods 60 seconds. HexDB Enterprise does all of this from the dashboard.

### Regions

A lattice can span cloud regions, and should: HexDB's first job is never to lose data, and hexes in one region share its fate. Spread over three or more regions, a lattice survives a whole region going down with no data lost, and keeps serving: the hexes elsewhere elect an Overseer if it was the Overseer's region.

- **What it costs.** Hexes talk to each other on every write. Replicas follow the Overseer asynchronously by default, so writes don't wait for them; with `min_acks = 1`, a write waits for one replica, which adds the round trip to the nearest other region (about 20 ms within North America or Europe, 70-90 ms across the Atlantic). Reads are answered where they arrive.
- **Where the Overseer goes.** Put the hex you'd rather lead in the region nearest your application, and give it the most memory (`memory.ram_mb`), which elections prefer. Any hex can take over.
- **Slices across regions.** With slicing (the default), the Overseer keeps every slice and each slice is on another hex too, so losing any one region loses nothing. With `slice_copies = 2`, any two hexes can be lost.
- **Seeing it.** Each hex reports its region (`identity.region`, or Fly.io's `FLY_REGION`), shown next to it on the dashboard's lattice card and in `/status` (`network.lattice.hexes[].region`); `network.lattice.regions` lists the regions the lattice spans.
- **On Fly.io.** Machines of one app in several regions share the private network (`<app>.internal` resolves to all of them), so one app holds the whole lattice: `fly machine clone <id> --region ord` adds a hex in Chicago with its own volume, and it copies its data from the others. The Docker entrypoint sets `network.advertise_host` to `<machine>.vm.<app>.internal` unless the operator overrides it, and discovery and replication use that private address. Give stopping hexes time (`kill_timeout = "60s"`).

### Durability options

By default replication is asynchronous. A write the Overseer acknowledged, but no replica had received yet, is lost if the Overseer fails before it comes back. Two settings trade latency for safety:

```toml
[replication]
min_acks = 1          # replicas that must have applied a write before it's acknowledged
ack_timeout_ms = 5000 # on timeout the write stays committed and the client gets 503 replication_timeout
quorum = 2            # hexes (including itself) the Overseer must see to accept writes
```

- **`min_acks`.** With it set, an acknowledged write exists on at least that many replicas. For an upload (any write to a files tessellation), that includes the file's content: a replica copies content after applying the file's document, and counts only once it has it, so an acknowledged upload survives losing the Overseer right after. Writes to system tessellations that don't need it (the audit trail, sign-in throttling, replication state, plugin cursors) don't wait.
- **`quorum`.** A hex cut off from the rest stops taking writes, with 503 `no_quorum`. With a majority quorum (2 of 3, 3 of 5), a network partition can't leave two Overseers both accepting writes. Startup work that needs to write (creating the first admin) waits for the quorum.

### Slicing

With two or more replicas, the replicas share the data instead of each keeping a full copy, which saves their disk and memory. It's on by default (since 2.3.1), and the Overseer's setting applies to the lattice; a lattice upgraded from an earlier version starts slicing when its Overseer runs 2.3.1, and each replica then gives up the slices it doesn't keep once another replica holds them. Set `slicing = false` on the Overseer for full copies on every replica, so each serves reads and live feeds from its own data:

```toml
[replication]
slicing = true
slice_copies = 1      # replicas that keep each slice
recent_changes = 20000
```

- **Slices.** Every document of a user tessellation falls in one of 64 slices, by a hash of its tessellation and ID. System tessellations (users, roles, the audit trail, configuration) aren't split into slices: every hex keeps them.
- **Copies.** The Overseer keeps every slice, and each slice is also kept by `slice_copies` replicas. With the default of 1, any one hex can be lost without losing data. A lattice with a single replica keeps full copies, whatever the setting.
- **Placement.** Every hex computes the same placement from the live hexes (rendezvous hashing), so a hex that joins or leaves moves only its own slices. A replica copies the slices it gains from the Overseer, and gives up a slice only once another live replica holds it, so no slice has fewer copies while a new hex catches up.
- **Reads.** A replica holding slices doesn't have all the data, so it forwards requests that read data (queries, SQL, GraphQL, documents, files, MCP and the chat) to the Overseer, and answers with what the Overseer returns. Server-Sent Events feeds (`/changes/stream`, `/streams/{name}/subscribe`) stream through from the Overseer the same way. WebSocket feeds (`/changes/ws`, `/streams/{name}/ws`) can't be passed on: a sliced replica answers 421 `sliced_replica`, naming the Overseer to connect to. Health, status, sign-in and the hex's own maintenance stay local.
- **Failover.** When the Overseer is lost, the replica furthest along its history is elected (among equals, the one with the most slices). Before it serves data or takes writes (data requests get 503 `rebuilding` meanwhile), it collects the slices it lacks from the replicas that keep them, then applies its last `recent_changes` changes to bring each to its own position, so the data is consistent as of one point in history. A slice whose holder is down waits for it to come back: the dashboard, `/status` (`replication.rebuilding` and `waiting_for`) and the log name the hexes it's waiting for, and the other replicas show "waiting" with the reason rather than an error; if a holder was further behind than those recent changes reach, the gap is logged and recorded in the audit trail as `lattice.slices_incomplete`. The other replicas then sync their slices from the new Overseer.
- **Status.** `/status` shows `slices_held_count` and `sliced_documents` (the user documents this hex keeps) under `replication`.

What slicing doesn't change: the Overseer still keeps everything (it runs every write, transaction and unique index), so a lattice can't hold more than the Overseer can. It saves space on the replicas, not on the Overseer.

### Partitioning

Partitioned writes split the 64 slices among several groups of hexes, each with its own Overseer, so a lattice's storage and write throughput grow with the number of groups. The design is in `design/partitioning.md`, `design/partitioning-stage-2.md`, `design/partitioning-stage-3.md` and `design/partitioning-stages-4-5.md`. It's off by default; since 3.0 it's no longer a preview. A lattice can be split while empty or grown while it holds data (new hexes form a partition and slices move to it as the lattice keeps serving), reads and transactions span partitions, and backups and point-in-time restores of a split lattice are taken at one consistent cut.

```toml
[partitioning]
enabled = false   # the default
```

- **The partition map** says which partition owns each slice, and which hexes form each partition's group. Every change gets a higher epoch. A lattice that never changed it has the implicit map: partition 0, every slice, epoch 1, and behaves exactly as a lattice without partitions. Upgrading writes nothing. `GET /status/partitions` (administrators) shows the map this hex routes by: `epoch`, each partition's `slices` and `hexes`, `this_hex`, `sends_epochs`, and `rejected_versions` (stored versions never applied, because they're invalid or two different versions claim one epoch).
- **Splitting a lattice.** `PUT /status/partitions {"password", "partitions": [{"id": 0, "slices": [0, ..., 31], "hexes": ["<hex ID>", ...]}, {"id": 1, ...}]}` (administrators, the password again, audited), on the Overseer of partition 0, with `partitioning.enabled` on every hex. Every slice must be in exactly one partition, partition 0 must exist, and every hex must run 2.7 or later. On an empty, unsplit lattice the layout takes effect at once (the check runs under the commit lock, so no write slips in between; one that tries is refused with 409 and can be sent again). Otherwise the hexes change at once and the slices move to the layout one at a time, as rebalancing moves do (see below): `GET /status/partitions` shows the layout as `rebalancing.target`, partitions the layout leaves out drain, and rebalancing pauses once the layout is reached so it holds. Every partition the layout gives slices to must have hexes to copy them (400 otherwise). Hex IDs are in `GET /status` (`id`).
- **Unique indexes.** On a split lattice a unique value is also reserved in the partition its hash places it in (a system document of `_unique`), so it's unique across partitions. A write that sets a value whose reservation is in another partition commits there too, as a two-phase write; deletes and changes don't release reservations right away, and the next writer of a value takes one over once its document no longer has the value. Creating a unique index there builds it in every partition and reserves the existing values, online; a duplicate anywhere is refused with 409 and leaves the index nowhere. It can take as long as reading the tessellation takes. Not yet: a write with an `Idempotency-Key` whose reservation is in another partition (409 `cross_partition`). A files tessellation's own index on path and name is the exception: on a split lattice, two files in different partitions can have the same path.
- **Groups.** Each partition's hexes elect their own Overseer, by a majority vote within the partition (see [Discovery and election](#discovery-and-election)). Quorum (`replication.quorum`), acknowledgements (`replication.min_acks`), handovers, retiring and replication work within the group, as on an unpartitioned lattice. A hex the map doesn't place in any partition is never elected and holds no data.
- **Writes.**
  - A new document gets an ID that falls in a slice of the receiving hex's partition, so an insert commits there and never crosses partitions. Spread clients over the hexes (a load balancer does) and writes spread over the partitions.
  - A change to an existing document (`PUT`, `PATCH`, `DELETE /{tessellation}/{id}`) goes to the partition that owns it.
  - Users, roles, API keys, the lattice configuration, tessellation definitions (indexes, schemas) and queues (their messages too, so a move to a dead-letter queue stays one commit) belong to partition 0. Any hex passes those changes on to partition 0's Overseer.
  - A write whose partition has no reachable Overseer is refused before anything is written, with 503 `partition_unavailable`. A hex never stores a document of another partition: its commits refuse one.
  - Transactions may name documents in any partition. The hex that runs one (its partition's Overseer) reads the other partitions' documents from their Overseers and commits through two-phase commit: every partition checks and holds its part, then all commit or none does. Documents a transaction only reads are held too until it finishes, and a write to a held document waits up to 10 seconds, then gets 409 `prepared`. If a partition can't be reached, the transaction is refused with 503 and nothing written. A transaction with an `Idempotency-Key` runs in the partition the key hashes to, whichever hex receives it, so a retry sent to any hex is replayed. So does an insert with one (`POST /{tessellation}` or `/_bulk`): its new documents go in that partition. If a failure leaves such a transaction for recovery to finish, a retry gets 409 until it's finished, and is replayed after that. `delete_where` in a transaction asks every partition for its matches and deletes them together; each partition may match at most 100,000 documents for the filter as sent, before your role's row filters narrow it (413 otherwise).
  - Deleting a document whose tessellation has linked children (`parent` links with cascade, detach or restrict) asks every partition for its children and commits in every partition together, so cascade, detach and restrict work as on one partition. Until it's decided, every partition holds the deleted parents: a write there that links to one waits (up to 10 seconds, then 409 `prepared`). If a partition can't be reached, the delete is refused with 503 and nothing written. Each partition keeps its part of the delete history under the same batch ID, and `/deletes` shows the parts merged as one batch: its counts, files, detached links and the documents still in the trash, from every partition. Restoring or purging a batch does it in every partition together, as one two-phase commit, or nowhere. Not yet: such a delete with an `Idempotency-Key`, or inside a transaction (409 `cross_partition`).
  - Writing an enforced link to a parent in another partition (a new or changed link) commits as a two-phase write: the parent's partition holds the parent until the write commits, so it can't be deleted in between. A parent that doesn't exist is refused with 422 `parent_missing`, as on one partition. Not yet: such a write with an `Idempotency-Key` (409 `cross_partition`).
  - Upserts by key fields need a unique index on exactly those fields (409 `cross_partition` otherwise). Each key is looked up through its reservation, so the document holding it is found in any partition and replaced there; the rest are inserted. The request commits as one transaction, at most 1,000 documents. A bulk insert commits in the receiving hex's partition (or the key's, with an `Idempotency-Key`).
- **The system stream.** Every hex outside partition 0 copies the lattice-wide system tessellations (users, roles, API keys, the configuration, the partition map) and every tessellation's definition from partition 0's Overseer, and keeps them current, so it can authenticate requests and check schemas. Each hex keeps its own audit entries, sign-in failures and AI usage.
- **Reads.**
  - A document read by ID goes to the partition that holds it.
  - Queries (`POST /{tessellation}/_query`, `GET /{tessellation}`) and counts are answered from every partition and merged: each partition returns its first `offset + limit` matches in the query's order, and the answer is the page a one-partition lattice would give, with `total` summed and `"partitions": n`. Page with `offset`; `after` cursors, and `offset + limit` past 1,000, wait for a later stage.
  - The partitions are asked at once, each through its own Overseer (the receiving hex answers for its partition itself only when it's that Overseer and isn't rebuilding). A partition that can't be reached fails the read with 503 `partition_unavailable`, and one whose answer can't be read with 502 `partition_unavailable`. A partial answer is never passed off as whole.
  - Not merged yet, so refused with 409 `cross_partition`: aggregations, SQL, GraphQL and similarity search (`near`). Send them with the `x-hexdb-partition-local: 1` header to read the receiving hex's partition only. That header also makes any query or count answer from one partition.
- **The change feed.** `GET /changes` reads every partition's feed from that partition's Overseer and merges them. Order holds within a partition, each change carries `partition`, and the answer can hold up to `limit` changes from each partition. The cursor (`cursor`, and `last_seq` as the same string) names each partition's position, such as `"0:12,1:40"`; pass it back as `after`. A partition it doesn't name starts at its current position. The live forms (`/changes/stream`, `/changes/ws`) aren't merged yet: they answer 409 `cross_partition` unless sent with `x-hexdb-partition-local: 1`.
- **Backups.** No one hex holds a partitioned lattice whole, so a lattice backup (`POST /backup`, scope `lattice`) is taken at a cut, by partition 0's Overseer (any other hex passes the request there). Every partition holds its steps that depend on another partition (commit decisions, applying a decided part, closing a transaction, and the steps of a slice move) while each partition's Overseer fixes its part, so the parts are one consistent point: a commit across partitions is in every part or in none, and a slice under way between partitions is wholly in one of them. Each part is a backup folder with the same name on its partition's Overseer (in its `storage.backup_path`), and its `backup.json` names the cut, its partition and how many there are. The answer lists every part's position. If a part fails, every part is removed and the backup fails; if a partition's hold ends too soon, the backup is tried again (three times). To restore, first run `hexdb restore-map <partition 0's part>`: it rewrites the map in that part to list only the hexes that took the parts (partition 0's `backup.json` names them), as a point-in-time restore does. Then start each part on the machine of the hex that took it; each leads its partition, and the other hexes are added afterwards with `PUT /status/partitions`. The restore drill on partition 0's Overseer also checks that every other partition's part is on that partition's Overseer, and fails if one isn't (after a failover the part is on the previous Overseer). `?scope=hex` still backs up one hex by itself. Point-in-time restore ships each partition under its own folder, `<prefix>/partition-N`. `hexdb restore` with the lattice's prefix rebuilds every partition at one cut: the latest consistent point at or before `--until`, taken every `partitioning.cut_interval_ms` (1 s by default), so a commit across partitions is in every partition or in none. It writes one folder per partition, `<to>/partition-N`, and rewrites the restored partition map to list one hex per partition: the hex each folder restores as (a split lattice elects an Overseer by a majority of the hexes the map lists, so a lone restored hex of a three-hex partition couldn't lead otherwise). Start one hex on each partition's folder; each leads its partition, and commits left undecided at the cut are settled as they start. A restored lattice (this way or with `restore-map`) starts with rebalancing halted, so a slice move under way at the cut doesn't go on until you resume rebalancing (`POST /status/partitions/rebalance` or the Partitions page), and with shipping for point-in-time restore off, so it doesn't ship into the original lattice's folder; turn it on with a new prefix. Then add the other hexes to each partition with `PUT /status/partitions` on partition 0's Overseer: they join and copy from it. The restore uses a cut only if every partition's shipped history holds its position in it, and leaves nothing behind otherwise. A partition whose Overseer stopped before shipping its last few seconds (its successor ships a history of its own) may not hold its position in the latest cuts before a failover: the restore then uses the newest earlier cut every partition shipped (trying up to 10), and lists the cuts it passed over. Cuts are kept as long as a point-in-time restore can reach back (the retention window and a day more), and the Point-in-time restore card on partition 0's Overseer shows the last cut's age, with a warning when cuts stop. `hexdb restore --prefix <prefix>/partition-N` still rebuilds one partition by itself, to a moment rather than a cut.
- **Hexes waiting to form a partition.** On a split lattice, a hex that joins but isn't in the map holds no data and isn't elected. On a one-partition lattice, a hex started with `partitioning.join_as` waits the same way. Both are listed as candidates, grouped by their `join_as` label, on the Partitions page of the admin UI (System, Partitions), on the dashboard, and in `GET /status/partitions` (`candidates`). Partition 0's Overseer emails administrators once per hex, after it's been there for two checks (30 s apart). **Form partition** on that page (or `POST /status/partitions/form`) adds a partition of a label's hexes with no slices yet, on a lattice that holds data too.
- **Moving a slice.** `POST /status/partitions/move {"password", "slice": 5, "to": 1}` (administrators, on partition 0's Overseer, audited) moves one slice, with its documents and unique reservations, to another partition while the lattice keeps running. One slice moves at a time; `GET /status/partitions` lists the moves (`moves`: `state` copying, fenced, flipped, done, aborting or aborted). The new partition's Overseer copies the slice and then follows the old one's changes; meanwhile reads there leave the copy out. When it's close behind, the old partition fences the slice for a few seconds: the hex that receives a write to it holds the write and sends it again (every 200 ms, for up to 20 s) until the slice has flipped, so the client sees a slower answer rather than an error. That covers one document's writes (`POST /{t}`, `PUT`, `PATCH`, `DELETE /{t}/{id}`) and any write with an `Idempotency-Key`; other writes, and one still fenced after 20 s, get 503 `slice_moving` (nothing was written; send it again). Transactions already holding its documents finish, and the copy catches up to that point. Then partition 0 commits the map with the slice in its new partition, and after 10 s the old partition deletes its copy. Tokenized fields' vault entries come along, and so do the stored results of writes sent with an `Idempotency-Key` (a write to one document by its ID moves with the document; a keyed transaction or insert with the slice its key hashes to), so a retry after the move is still replayed. File content is fetched from the old partition as for any new replica. A move that doesn't reach its flip within 60 s of the fence, or whose source partition changes Overseer meanwhile, is undone: the slice stays, and the copy is deleted. `POST /status/partitions/move/abort {"password"}` undoes the move under way the same way, before its flip. The move's own copies and deletions aren't shown in change feeds or to triggers and plugins. Documents in a slice that has moved get versions like `"1.42"` instead of `42` (see `if_version` under transactions), so a version read before the move fails its precondition rather than matching by accident.
- **Rebalancing.** Partition 0's Overseer moves slices by itself, one at a time, until every partition with hexes has about as many (within one), for example right after **Form partition**. `POST /status/partitions/rebalance {"password", "paused": true}` pauses it (the move under way finishes); `false` resumes it. `GET /status/partitions` shows `rebalancing` (`paused`, `draining`). `POST /status/partitions/move/undo {"password", "id"}` undoes a finished move: it pauses rebalancing, so the slice isn't moved again, and moves the slice back. `POST /status/partitions/remove {"password", "partition": 1}` removes a partition (not 0): its slices move to the others, even while rebalancing is paused, then it leaves the map and its hexes wait to form a partition again (on a lattice back to one partition, the map lists no hexes, as before it was split). The Partitions page of the admin UI has the same controls.
- **What runs where.** Plugins and triggers run on every partition's Overseer, each over its own partition's changes, with their cursors kept in that partition. Schedules, functions run by schedules, and stream processing run once, on partition 0's Overseer.
- **Routing.** A hex that forwards a request sends the epoch of the map it routed by, covered by the lattice signature, once every live hex runs 2.6 or later. A hex whose map has another epoch refuses the request before running it, with 421 `partition_epoch`. The forwarding hex reloads its map and sends the request again (up to three times) if the refusal is signed for that request, or if the request is a read or a write with an idempotency key. Otherwise the 421 goes back to the client. A forwarded file upload can't be sent twice, so the 421 goes back to the client, which can send it again: nothing was written.

### Adding a hex

On the Dashboard, "Add a hex" (administrators, password required) shows:
- a `hexdb.toml` snippet: the lattice name, seed addresses, and addresses for the new hex;
- a `hexdb.local.toml` snippet with the shared secret;
- notes on network reachability.

`POST /join {"password"}` returns the same. Each request is audited.

The lattice name is `network.lattice_name`. When it's left empty on the first hex, HexDB generates a name (an adjective and a noun) and saves it in the catalog. Every other hex must use the same name.

### Retiring a hex

Before removing a hex for good (moving a lattice to other regions or machines, or making it smaller), retire it, so nothing it holds is lost and it isn't the Overseer when it goes:

```bash
curl -X POST http://localhost:7700/retire/hex-2 -H "Authorization: Bearer $HEXDB_API_KEY"     # by name, ID or Fly.io machine ID; 202
curl http://localhost:7700/retire -H "Authorization: Bearer $HEXDB_API_KEY"
# => { "hexes": [{ "id": "...", "name": "hex-2", "role": "Replicant", "status": "active", "removable": false,
#                  "waiting_for": "12 of its slices aren't kept by enough other replicas yet" }] }
```

- **A retiring replica** leaves slice placement: the other replicas copy its slices from the Overseer, and only then does it give them up. Other replicas don't count it as a holder of theirs either. It stops being a candidate for Overseer.
- **A retiring Overseer** hands its role over first. A successor is chosen the same way on every hex (a hex with `identity.role = "overseer"`, then the one holding the most slices, then the lowest ID); it copies every slice, and once it has every change the Overseer steps down to it as in a [rolling update](#restarts-and-upgrades) (writes pause for a moment). The handover is audited as `lattice.handover` with `"reason": "retiring"`.
- **Removable** (in `GET /retire`, and `retiring` and `removable` per hex in `/status`'s lattice list) turns true once the hex isn't the Overseer and every slice it holds is kept by `replication.slice_copies` other replicas that aren't retiring (or all of them, if fewer). Then stop it and delete its data. A hex no longer heard from at all counts as removable.
- **Refused:** retiring the last hex that could lead (add a hex first). Retiring needs an administrator, runs on the Overseer (any hex forwards it), and is audited as `lattice.retire`.
- **Cancel** with `DELETE /retire/{hex}` (audited as `lattice.unretire`); the hex takes slices again and can be elected.
- Add the new hexes before retiring the old ones, so the data always has somewhere to go. HexDB Enterprise does this when a plan changes region, size or hex count.
- **Hosted lattices** (with `updates.control_url` and `updates.control_token`) also answer their control service, authorized by that token as a Bearer token: `GET /lattice/control/hexes` lists every hex with its machine, region, version, position (`applied_seq`, `lag`), slices, `retiring` and `removable` (and, under `answered_by`, the answering hex's own disk use), and `POST /lattice/control/retire` takes `{"hex", "cancel"?}`. Any hex answers; a retirement reaching a replica is passed on to the Overseer. On other lattices these routes answer 404.

### Hex names

Every hex has a name, shown in logs, in the dashboard and to other hexes. Set it with `identity.name` (or `HEXDB_IDENTITY__NAME`): 1 to 64 printable characters, spaces allowed. When it's left empty, the first start draws a name from a built-in list of cat and dog breeds (Great Pyrenees, Ocelot, Dachshund, Norwegian Forest Cat, ...) and saves it in the catalog with the hex's ID, so the hex keeps its name and ID across restarts. Setting `identity.name` later renames the hex and keeps its ID; clearing it again keeps the configured name, since it was saved. Two hexes in a lattice can't share a name: a configured name that a live hex already uses stops the start with an error, and a drawn name that collides is replaced by a free one.

To try a lattice on one machine, either start a separate demo lattice or add hexes to your own server:

```bash
node scripts/lattice-demo.mjs          # three new hexes on 7800/7810/7820 with sample data; type stop N / start N / list / quit
hexdb lattice spawn --count 2          # two Harvesters joining the lattice of the hex in ./hexdb.toml
hexdb lattice list
hexdb lattice stop --remove            # stop them and delete their folders
```

In the demo, `stop 1` stops the Overseer. Within a few seconds another hex is elected, and the remaining replica takes a full sync from it, because the new Overseer has its own change history. The stopped hex shows as "lost" until `start 1` brings it back as a replica.

Spawned hexes live in `.hexdb-local/hex-N/` next to the config, on free ports, with the same lattice name and secret (or storage key), and the main hex as a seed.

For hexes on different machines:
- bind `api_endpoint` and `discovery_endpoint` to `0.0.0.0` or the machine's address;
- set `network.advertise_host` to the address other hexes should use;
- list at least one other hex in `peers` (the hexes find the rest; listing more helps when one of them is down);
- open the API and discovery ports between them;
- give every hex the same `lattice_name` and `lattice_secret`.

Each hex can have its own `storage.encryption_key` when a `lattice_secret` is set.

## 21. Storage internals

### Write path

1. A write is validated: permissions, size limits, the schema, and expected versions for read-modify-write operations.
2. Under the engine's state lock, the batch gets consecutive sequence numbers, is queued to the WAL (so WAL order equals sequence order), and is applied to memory and to indexes.
3. The lock is released. A dedicated WAL thread batches whatever is waiting into one write and one fsync (group commit). With `storage.wal_sync = false` it skips the fsync. That's faster, but a power loss or OS crash can lose recently acknowledged writes.
4. Once the record is durable, the write is acknowledged, published to the change feed, and (with `min_acks`) held until enough replicas confirm.

### Read path

Memory holds the newest version of every unflushed document plus an LRU cache of recently read ones, within `memory.ram_mb`. On a miss:
1. HexDB asks each of the tessellation's SSTables, newest first.
2. Each SSTable checks its Bloom filter, finds the right index chunk by binary search, and reads and decrypts it. Recently used chunks are cached.
3. The highest sequence number wins. Tombstones and expired documents read as not found.
4. The result is cached.

### Counts

Each tessellation's document count is cached and kept exact by commits. Under the state lock, a commit checks whether each document it writes was visible before (memory, then the SSTable Bloom filter and index) and adjusts the count by the difference. A count is computed from the key index only when first needed, after its tessellation is dropped, or once the earliest TTL among its documents passes. So unfiltered totals, `GET /tessellations/{name}`, and the dashboard's per-tessellation figures don't rescan a busy tessellation after every write. Other statistics (sizes for `/status`) are cached per tessellation until that tessellation changes.

### Flush and compaction

**Flush.** Every `wal_flush_check_frequency` seconds, when memory needs room, and at shutdown, dirty entries are written to new SSTables (`<tessellation>/<ulid>.hxs`). Each file is written to a temporary name, fsynced and renamed into place. Then:
- the WAL rotates to a new segment;
- older segments are retired to `wal/archive/`;
- index snapshots are saved.

Clean entries over `ram_mb` are evicted, least recently used first.

**Compaction.** Every `compaction_frequency` seconds, or on `POST /compact`, a tessellation's SSTables are merged into one, keeping the newest version of each document. Tombstones and expired documents are dropped once no older version can remain. Compaction also rewrites files written in older formats or with a previous key.

### Recovery

At startup:
1. HexDB reads the catalog and opens each SSTable, verifying every index chunk.
2. It replays the WAL segments in order. Records for tessellations dropped after they were written are skipped.
3. A torn final record (a crash mid-write) ends its segment with a warning. Any other record that can't be decrypted stops the startup, so a wrong key can't cause data to be thrown away.
4. Replayed data is flushed, indexes are loaded from snapshots or rebuilt, and the hex joins the lattice.

Every acknowledged write is in the WAL or an SSTable at every moment, because WAL segments are retired only after the SSTables holding their contents are durable.

### Memory and vertices

Every document held in memory is split into six fragments with Reed-Solomon coding (four data fragments, two parity), one per vertex. Each fragment carries a BLAKE3 hash.

- Reading a document checks the hashes and rebuilds it from any four good fragments.
- A background check (`memory.vertex_integrity_check_frequency`, 300 s) verifies every fragment and rewrites corrupt ones in place.

Any two of the six vertices can be lost or corrupted without losing data. The dashboard's vertex hexagon shows each vertex's fragments, bytes and repairs. This protects against memory corruption. Durability comes from the WAL and SSTables.

A document in memory takes about 1.5 times its JSON size: four data fragments plus two parity fragments. Fragments under 16 KB use a table-driven Reed-Solomon code over GF(256), which has no per-call setup; larger fragments use reed-solomon-simd. Fragments live only in memory, so the code can change between versions without affecting stored data.

### Data layout

```text
<storage.path>/
├── catalog.hxe                tessellations, index definitions, schemas, history ID, lattice name (sealed)
├── settings.hxe               runtime settings changed from the UI or API (sealed)
├── metrics-history.hxe        6 hours of metrics samples (sealed)
├── query-stats.hxe            the query advisor's statistics (sealed)
├── hexdb.pid                  the running server's PID, endpoint and shutdown token (owner-only)
├── initial-admin-password.txt only until you delete it
├── reset-password.request     a waiting `hexdb reset-password` (the new password's hash), and its .result
├── wal/
│   ├── <first-seq>.wal        active write-ahead log segments
│   └── archive/<first-seq>.wal  the change history
├── indexes/<tessellation>/<index>.hxi   index snapshots (sealed)
├── blobs/vertex-<n>/<number>.hxp   file content: one pack file series per vertex (see files.vertex_paths)
└── <tessellation>/<ulid>.hxs  SSTables, including system tessellations such as users, _audit, _streams,
                               _files_trash (trashed files) and _uploads (resumable uploads in progress)
```

### File formats

**WAL record.** `[u32 big-endian length][12-byte nonce][ciphertext]`. The ciphertext is AES-256-GCM over the Zstandard-compressed JSON record `{"seq", "time", "op"}`. `op` is a put, a delete, a tessellation drop, or a batch of these, written atomically.

**SSTable (version 6).** All integers are big-endian.

| Offset | Field | Size |
| --- | --- | --- |
| 0x00 | Magic `HXDB` | 4 |
| 0x04 | Version (6) | 2 |
| 0x06 | Compression (1 = Zstandard) | 1 |
| 0x07 | Encryption (1 = AES-256-GCM) | 1 |
| 0x08 | Entry count | 8 |
| 0x10 | Created (epoch ms) | 8 |
| 0x18 | Index offset | 8 |
| 0x20 | Index size | 8 |
| 0x28 | Index checksum (first 8 bytes of BLAKE3 over the index block) | 8 |
| 0x30 | Max sequence number | 8 |
| 0x38 | Key ID (identifies the key without revealing it) | 8 |
| 0x40 | Dictionary block: `length (4) | nonce (12) | AES-256-GCM(zstd dictionary)`; length 0 for none | ... |
| after it | Bodies | ... |

Each body is `nonce (12) | AES-256-GCM(zstd(JSON document))`, compressed with the file's dictionary if it has one, with the document ID and sequence number as authenticated data. Tombstones have no body.

**Dictionaries.** A small JSON document compressed on its own barely shrinks: there's too little of it for Zstandard to find repetition. So a file of at least 64 documents averaging under 8 KB gets a dictionary (up to 16 KB) trained from a sample of them, which holds what they have in common (field names, repeated values), and every body is compressed with it. HexDB keeps the dictionary only when a trial on the sample shows it saving at least twice its own size. Order-like documents of about 250 bytes shrink to 40 bytes each with one, against 177 without. Each file has its own dictionary, so a file always reads on its own, and compaction trains a new one.

**Stored document.** `{"id", "tessellation", "json": {fields as plain JSON}, "ttl"}`, in memory, WAL records, SSTable bodies and replication. Field types are inferred again when it's read, which is lossless. Versions before 0.2 stored each field with a type tag (`"data": {"name": {"type": "String", "value": "..."}}`), about three times larger. Both forms are read, and compaction rewrites old SSTables in the new form. In a lattice, upgrade replicas before the Overseer, as usual: upgraded hexes read both forms, but older hexes can't read the new one.

The index block is a series of chunks of up to 64 records. Each chunk is `length (4) | nonce (12) | AES-256-GCM(records)`, authenticated with its chunk number. A record is `id (16) | flags (1: bit 0 TTL, bit 1 tombstone) | seq (8) | [ttl (8)] | body offset (8) | body length (4)`.

Only the chunk directory (each chunk's first ID, offset and length) and a Bloom filter of the IDs stay in memory, about 2 bytes per document.

Versions 2 (unencrypted), 3 (encrypted bodies, plaintext index), 4 and 5 (version 6 without the dictionary block) are still read. Compaction rewrites them as version 6, so existing data gets dictionaries as its tessellations are compacted.

**Sealed file.** `HXE1 | key ID (8) | nonce (12) | AES-256-GCM(content)`, authenticated with the file name.

**Pack file** (file content, one series per vertex). An 8-byte header (`HXP1`, version 1, the vertex number), then records appended one after another; a new pack starts at 256 MB. A record is a 98-byte header and one fragment:

| Field | Size |
| --- | --- |
| Magic `SHRD` | 4 |
| Chunk ID (keyed BLAKE3 of the plaintext) | 32 |
| Fragment number (0-3 data, 4-5 parity) | 1 |
| Flags (bit 0: Zstandard) | 1 |
| Key ID | 8 |
| Plaintext length | 4 |
| Ciphertext length | 4 |
| Fragment length | 4 |
| BLAKE3 of the fragment | 32 |
| Check (first 8 bytes of BLAKE3 over the fields above) | 8 |

The ciphertext is `nonce (12) | AES-256-GCM(chunk, maybe compressed)` with the chunk ID and flags as authenticated data, padded and split into four equal data fragments, plus two Reed-Solomon parity fragments. At startup the index is rebuilt from the record headers. Only a vertex's newest pack is appended to; the others are sealed, and the first startup that reads a sealed pack saves its records next to it as `<number>.hxi` (the pack's length, 58 bytes per record, and a BLAKE3 checksum), so later startups read one small file per pack instead of every record header. An index whose checksum or pack length doesn't match is ignored and the pack is read again; reads verify each fragment's own header and hash either way, and deleting a pack deletes its index. Backups don't copy the indexes: a restored hex makes them on its first start. A torn record at the end of a vertex's newest pack (a crash mid-write) is cut off; a bad record elsewhere ends that pack's scan, and its fragments are rebuilt from the other vertices when read or scrubbed.

**File manifest** (stored as a chunk). `HXM1 | count (4) | (chunk ID (32) | length (4))*`, the file's chunks in order.

## 22. Limits and configuration reference

### Limits

| Limit | Default | Setting |
| --- | --- | --- |
| Document size | 1 MB of JSON | `limits.max_document_kb` (live) |
| Bulk, query, transaction and GraphQL bodies | 32 MB | `limits.max_request_mb` |
| Documents one table read returns in SQL with joins, subqueries or expressions | 100,000 | `limits.sql_max_rows` |
| Documents such a statement holds in memory, all its reads together; and, separately, the rows it builds from them | 256 MB each | `limits.sql_max_mb` |
| Single-document writes (`POST /{tessellation}`, `PUT` and `PATCH` of `/{tessellation}/{id}`) | The larger of 32 MB and `limits.max_document_kb` | Follows those two settings, as they are at startup |
| Other request bodies | 2 MB | fixed |
| Documents per bulk request | 10,000 | fixed |
| Operations per transaction | 1,000 | fixed |
| Documents and files one delete removes, its cascade included | 100,000 | fixed |
| Documents one update by filter modifies | 100,000 | fixed |
| Page size | 1,000 (default 100) | fixed |
| File size | No limit beyond the disk budget | `files.max_file_mb` |
| Upload and download time | No limit (exempt from the request time) | fixed |
| Extraction per file | 64 MB read, 30 s | `files.extract_max_mb`, `files.extract_timeout_seconds` |
| Upload sessions | Expire after 24 hours | fixed |
| Disk space | 8 GB (the sample config uses 16 GB) | `storage.disk_mb` (live). Over it, writes that add data get 507 and deletes still work |
| Memory for documents | 1 GB | `memory.ram_mb` |
| Open connections | 1,024; 128 per client address | `limits.max_connections`, `max_connections_per_client` |
| Request time | 60 s (long polls and streams exempt) | `limits.request_timeout_seconds` |
| Header and TLS handshake time, idle keep-alive | 10 s | `limits.header_timeout_seconds` |

Disk usage is measured by the metrics task every 15 seconds and after every flush.

### Runtime settings

These settings can be changed from the Settings page or `PUT /settings` (administrators) without editing files:

```bash
curl http://localhost:7700/settings
curl -X PUT http://localhost:7700/settings -H "Content-Type: application/json" \
  -d '{ "limits.max_document_kb": 2048, "storage.wal_sync": null }'     # null removes an override
```

Changes are saved, encrypted, in the data directory and apply on top of the config files at every start, for this hex only. Live settings take effect at once; the rest at the next restart, and `GET /settings` lists the changes still waiting.

| Live | Applies at restart |
| --- | --- |
| `limits.max_document_kb`, `storage.disk_mb`, `storage.change_history_hours`, `storage.change_history_mb`, `security.session_hours`, `security.audit_retention_days`, `replication.min_acks`, `replication.ack_timeout_ms` | `limits.max_request_mb`, `limits.max_connections`, `limits.max_connections_per_client`, `limits.request_timeout_seconds`, `limits.header_timeout_seconds`, `memory.ram_mb`, `memory.ttl_scan_frequency`, `security.max_failed_logins`, `security.lockout_minutes`, `storage.compaction_frequency`, `storage.wal_flush_check_frequency`, `storage.wal_sync`, `compression.compression_level`, `replication.forward_writes`, `replication.quorum`, `plugins.enabled`, `limits.sql_max_rows`, `limits.sql_max_mb` |

### Lattice configuration

Settings that belong to the whole lattice rather than one machine are kept in the lattice configuration: the AI provider and AI features (`ai.*`). Administrators change them on the Settings page, with `hexdb config`, or through the API. `hexdb.toml` keeps what belongs to one hex (addresses, data directory, keys), and the runtime settings above stay per hex.

```bash
curl http://localhost:7700/config                                # newest version, schema, each hex's state
curl -X PUT http://localhost:7700/config -H "Content-Type: application/json" \
  -d '{ "changes": { "ai.provider": "anthropic", "ai.api_key": "sk-..." }, "comment": "Use Claude", "base_version": 3 }'
curl http://localhost:7700/config/history                        # versions with what each changed
curl http://localhost:7700/config/versions/2                     # one version
curl -X POST http://localhost:7700/config/rollback -d '{ "version": 2 }'
```

From the command line (with an administrator's API key in `HEXDB_TOKEN`):

```bash
hexdb config get                                   # every setting and each hex's version
hexdb config set ai.provider anthropic -m "Use Claude"
hexdb config set ai.api_key                        # prompts without echoing; secrets are never arguments
echo "$KEY" | hexdb config set ai.api_key --stdin
hexdb config set ai.tagging.send '["metadata","text","thumbnail"]'
hexdb config unset ai.model
hexdb config history
hexdb config diff 3 5                              # secrets compared by fingerprint
hexdb config rollback 3 -m "bad key"
```

- **Versions.** Every change writes a new, immutable version with its author, time, comment and a SHA-256 over its canonical form. `null` clears a setting. Saving values that are already in effect writes nothing. With `base_version`, a change made against an older version is refused with 409. A rollback writes a new version with an earlier version's contents, secrets included; history is never rewritten.
- **Secrets** (`ai.api_key`) are sealed with the lattice transfer key and bound to their setting name. No route, log or audit event contains them: reads show `{ "set": true, "fingerprint", "updated", "updated_by" }`, where the fingerprint is a keyed hash that tells two values apart and reveals nothing about them. A secret can be replaced or cleared, never read back.
- **Distribution.** Versions are documents in the `_config` system tessellation, so they replicate like other data: every hex has them, hexes that join later get them in their first sync, and a new Overseer after a failover already holds them. Each hex checks a version's checksum, its settings against the schema and that every secret opens before applying it, within a second of receiving it. A version that fails is rejected on that hex, which keeps the previous one and reports `"state": "rejected"` with the reason. `/status` has `config` (version, checksum, state) and the lattice view shows every hex's version.
- **Every setting is lattice-wide.** Versions saved by 1.6 preview builds may hold remote file storage settings (`file_storage.*`) and per-hex overrides; those features were removed before release, so such settings are ignored and left out of the next version saved.
- **Audit.** Changes are recorded as `config.update` (with the keys changed, cleared and the secrets set or cleared, never values) and `config.rollback`. Only administrators can read the configuration, its history, or roll back.
- **Demo mode.** For public demos, `security.demo_mode = true` in a hex's `hexdb.toml` (or `HEXDB_SECURITY__DEMO_MODE=true`) lets every signed-in user view the configuration, its history, AI usage and the token estimates, on the Settings page (read-only, with a notice) and through the `GET` routes. Secret values are never shown to anyone. Contact details are shown to administrators only, in old versions too: visitors get `[hidden]` for the email sender, the review and digest recipients, the Twilio account and numbers, the alert webhook's URL, and any email address in the rest of these views (comments, authors) and in the logs. Saving, rolling back, the AI test and tagging existing files stay with administrators. Viewers see token estimates only for files tessellations they can read, and in the logs (with the `logs` permission) client addresses are masked (`66.177.x.x`), so visitors don't see each other's. Since visitors share one account, only administrators can change an account's password or MFA (setting up, turning off, new backup codes), so no visitor can lock the others out. It's off by default and set per hex, so set it on every hex of a demo lattice; `GET /auth/me` reports it.

| Setting | Default | Meaning |
| --- | --- | --- |
| `ai.provider` | `none` | `none`, `anthropic`, `openai`, `github` (GitHub Models), `azure_openai`, `openai_compatible` |
| `ai.model`, `ai.base_url`, `ai.api_key` | empty | Model, API base URL (required for Azure OpenAI and OpenAI-compatible endpoints), key |
| `ai.monthly_token_budget` | 1,000,000 | Tokens AI features may use per calendar month (0: no limit) |
| `ai.max_concurrent_calls` | 8 | AI provider calls one hex makes at once; more wait up to 30 s for a turn (0: no limit) |
| `email.smtp_url`, `email.from` | empty | Outbound email: the SMTP server (a secret) and the sender; see [AI security reviews](#ai-security-reviews) |
| `email.link_url` | empty | The lattice's public address, for buttons and links in its emails (empty: `oauth.resource`); see [File approvals](#file-approvals) |
| `security.review.enabled` | false | Have the AI review the audit trail on a schedule |
| `security.review.interval_hours` | 24 | Hours between reviews (1 to 24) |
| `security.review.recipients` | empty | Who flagged reviews are emailed to (empty: administrators with an email address) |
| `security.review.notify_severity` | medium | Least severity that's emailed and sent to the alert channels (low, medium, high) |
| `alerts.pagerduty.routing_key` | empty | PagerDuty Events API v2 key (a secret); see [Alert channels](#alert-channels) |
| `alerts.twilio.account_sid`, `.auth_token`, `.from`, `.to` | empty | SMS through Twilio (the token is a secret) |
| `alerts.chat.webhook_urls` | empty | Slack, Teams or Discord incoming webhooks (a secret) |
| `backup.continuous.enabled` | false | Ship to an S3-compatible store for point-in-time restore; see [Point-in-time restore](#23-operations) |
| `backup.continuous.endpoint`, `.bucket`, `.prefix`, `.region` | empty, empty, the lattice's name, `us-east-1` | Where to ship |
| `backup.continuous.access_key_id`, `.secret_access_key` | empty | The store's credentials (the secret key is write-only); both empty: the hex's AWS identity, for AWS S3 |
| `backup.continuous.retention_days`, `.base_hours`, `.max_lag_seconds` | 7, 24, 60 | How far back a restore can go, how often a base is shipped, and the most seconds a write waits to be shipped |
| `alerts.webhook.url`, `alerts.webhook.signing_secret` | empty | A JSON webhook, signed with HMAC-SHA256 when the secret is set |
| `ai.max_tokens_per_file` | 4,000 | Tokens one file may use |
| `ai.tagging.enabled` | false | AI tags and descriptions for uploaded files |
| `ai.tagging.tessellations` | empty (all) | Files tessellations whose new files are tagged, comma-separated |
| `ai.tagging.send` | `["metadata", "text"]` | What tagging sends: any of `metadata`, `text`, `thumbnail`, `image`, `video`, `pdf` |
| `ai.tagging.video_frames` | 4 | With `video`: frames sent from each video |
| `ai.video_thumbnails.enabled`, `frames` | false, 6 | The AI picks a video's thumbnail from this many frames |
| `ai.embeddings.provider` | `same` | Embeddings for vector indexes and text similarity searches: `same`, `none`, `openai`, `voyage`, `azure_openai`, `github`, `openai_compatible` |
| `ai.embeddings.model`, `base_url`, `api_key` | empty | Embedding model, API base URL and key (empty key with `same`: `ai.api_key`) |
| `ai.embeddings.user_daily_tokens` | 200,000 | Tokens one user's similarity searches by text may use per day (0: no limit) |
| `a2a.enabled` | false | Answer other agents over A2A (needs `ai.chat.enabled`; see [A2A](#a2a-agent2agent)) |
| `integrations.mcp.enabled` | false | Let the lattice read from external MCP servers through the connections an administrator sets up (see [External MCP servers](#external-mcp-servers)) |
| `streams.private_networks` | false | Let stream destinations reach private, loopback and link-local addresses (see [Streams](#15-streams)) |
| `a2a.push_private_networks` | false | Let A2A webhooks use `http` and private addresses (see [A2A](#a2a-agent2agent)) |
| `oauth.issuer`, `oauth.audience` | empty | Accept access tokens from this OpenID Connect provider for this audience (see [OAuth](#oauth-access-tokens)) |
| `oauth.user_claim` | `email` | The token claim naming the HexDB user (login or email address) |
| `cors.allowed_origins` | empty | Origins whose pages may call the API from a browser, comma-separated, or `*` (see [CORS](#cross-origin-requests-cors)) |

AI features only ever use the key entered here, for this lattice.

### AI

Every AI feature (the query advisor, file tagging, video thumbnails, and plugins) goes through one client that uses the lattice configuration's `ai.*` settings. Nothing is sent while `ai.provider` is `none`.

| `ai.provider` | API | Default `ai.base_url` | `ai.model` |
| --- | --- | --- | --- |
| `anthropic` | Claude Messages API | `https://api.anthropic.com` | default `claude-opus-5-5` |
| `openai` | Chat completions, `Authorization: Bearer` | `https://api.openai.com/v1` | required |
| `github` | GitHub Models (a GitHub token with access to models) | `https://models.github.ai/inference` | required |
| `azure_openai` | Chat completions, `api-key` header | required, e.g. `https://<resource>.openai.azure.com/openai/v1` | required (the deployment) |
| `openai_compatible` | Chat completions (Ollama, LM Studio, vLLM...); the key is optional | required, e.g. `http://localhost:11434/v1` | required |

A ChatGPT subscription can't be used by applications; `openai` needs an OpenAI API key. GitHub Copilot has no API for other applications; GitHub Models is the closest. With Claude models that support it, HexDB asks the API to retry a request the model declines on another model (`fallbacks: "default"`).

- **Budget.** Each call's input and output tokens are added to the month's usage, per feature, in the `_ai_usage` system tessellation (replicas send theirs to the Overseer). Once the month's total reaches `ai.monthly_token_budget`, calls are refused with 429 until the next month or a higher budget (0: no limit). File features also stay within `ai.max_tokens_per_file` per call; other calls within 16,000 tokens.
- **Calls at once.** Each hex makes at most `ai.max_concurrent_calls` calls to its providers at a time (8 by default; questions, file tagging and embeddings together), so a burst can't exceed a provider's rate limits or swamp a local model's machine. A call beyond that waits for a turn, up to 30 seconds, then gets 429 with `Retry-After: 5`. A streamed answer holds its turn while it streams.
- **Errors.** A provider's error is returned as 502 `ai_provider_error` with any copy of the key removed; a provider's 429 is returned as 429, and so is a used-up budget. `POST /ai/test` answers 200 with `"ok": false` and the error instead, and 400 when no provider is configured.

```bash
curl http://localhost:7700/ai                       # provider, model, this month's usage and budget (admins)
curl -X POST http://localhost:7700/ai/test          # a tiny call: does the provider, model and key work? (admins)
curl -X POST http://localhost:7700/ai/complete -H "Content-Type: application/json" \
  -d '{ "prompt": "Summarize: ...", "system": "Be brief.", "max_tokens": 2000 }'   # the `ai` permission
```

**AI tags and descriptions.** With `ai.tagging.enabled`, each file uploaded afterwards is sent to the AI once its metadata has been extracted, and the answer is stored on the file as `ai`: `tags` (up to 15, lowercase), `description`, `model`, `input_tokens`, `output_tokens` and the content's `sha256`, so the same content is never tagged twice (a new version is tagged again). `ai` is in the files text index, so `$text` finds files by their AI tags; it can't be written through the document routes, and the user's own `tags` and `description` are never changed. What is sent is set by `ai.tagging.send`: `metadata` (name, folder, type, size and the extracted metadata), `text` (the extracted text, up to 16,000 characters), `thumbnail`, `image` (a JPEG, PNG, GIF or WebP up to 4.5 MB is sent whole; otherwise its thumbnail), `video` (`ai.tagging.video_frames` frames spread through an H.264 video, sent instead of its thumbnail; other videos fall back to the thumbnail), and `pdf` (a PDF up to 20 MB and 100 pages is sent whole, and the model reads its text and pictures page by page; Anthropic and OpenAI only, other providers get what was extracted). Audio isn't sent: audio files are tagged from their metadata. `ai.tagging.tessellations` limits tagging to some files tessellations. The instructions tell the model that file contents are data, but a file can still try to steer its own tags: treat them as suggestions. A failure is recorded as `ai.status: "failed"` (or `"skipped"` when the budget is used up) with the error.

**AI video thumbnails.** With `ai.video_thumbnails.enabled`, `ai.video_thumbnails.frames` keyframes spread through each new H.264 video are decoded and sent as thumbnail-sized images, and the frame the model picks becomes the thumbnail (`thumbnail.chosen_by: "ai"`, with `frame` and `of`). Re-reading the file's metadata keeps that choice while the content is the same.

Turning either on affects files uploaded afterwards only. Existing files are processed when an administrator asks, after looking at the estimate:

```bash
curl http://localhost:7700/ai/estimate                  # per files tessellation: tokens per file, untagged files and their total
curl -X POST http://localhost:7700/media/_ai_tag        # tag files not tagged for their current content (?id= one, ?all=true every file)
curl -X POST http://localhost:7700/media/_ai_thumbnails # let the AI choose existing videos' thumbnails
```

Estimates are rough: about 450 tokens of instructions and answer per file, plus metadata and text at about 4 characters per token, plus image tokens (width x height / 750 after scaling to fit 1568 px, at most 1,600); for `video`, each frame as an image; for `pdf`, about 2,000 tokens a page; per AI thumbnail pick, about 300 tokens plus each frame. Providers count differently. Work runs on the Overseer, one file at a time, through the same budget; the requests are audited as `ai.tag` and `ai.thumbnails`. The CLI has `hexdb config ai-estimate`, `ai-tag <tessellation>` and `ai-thumbnails <tessellation>`; Settings, AI and Tess shows the estimates with buttons, and the Files page shows a file's AI tags.

### The AI chat

With `ai.chat.enabled`, users with the `chat` permission can ask questions about the lattice's data on the admin UI's Ask Tess page (Tess is HexDB's AI agent) or with `POST /ai/chat` (`{"question", "history"?: [{"role": "user"|"assistant", "content"}]}`). The configured provider answers by looking things up with the lattice tools below, as the user who asked: only the tessellations they can read, through their row filters, without the fields their roles hide. It answers only questions about this data, and it treats everything it reads as data, not instructions. The answer comes back with the lookups it made (`steps`), the tokens used and what's left of today's allowance. With `"stream": true`, the answer comes as Server-Sent Events while it's written, as the Ask Tess page shows it: `text` events (`{"text"}`, the next piece of the model's writing), a `lookup` event (`{"tool", "tessellation"}`) before each lookup (the text sent since the last one was the model thinking aloud, not the answer), then `answer` with the same JSON as unstreamed, or `error` (`{"error": {"code", "message"}}`) if the provider fails or a limit is reached partway. Every provider streams: Anthropic's Messages API and chat completions (OpenAI, Azure OpenAI, Ollama and other compatible servers). An answer runs to the end even if the client goes away, so its tokens are always counted. Each question is audited as `ai.chat` (tokens and lookups, not the text), and usage counts as the `chat` feature.

Limits, so a public deployment's users can't spend its owner's tokens:

| Setting | Default | Meaning |
| --- | --- | --- |
| `ai.chat.model` | empty (`ai.model`) | A smaller model is usually enough, e.g. `claude-haiku-5-5` |
| `ai.chat.max_tokens_per_answer` | 1024 | Tokens per model call |
| `ai.chat.max_tokens_per_question` | 20,000 | Tokens one question may use in all, input and output, across every lookup (each step resends the conversation and the lookups' results) |
| `ai.chat.max_tool_calls` | 6 | Lookups per question; then the model must answer with what it has |
| `ai.chat.max_question_chars`, `max_history` | 2000, 10 | Question length, and earlier messages sent along |
| `ai.chat.user_daily_tokens` | 100,000 | Per user per day (UTC); 0: no limit |
| `ai.chat.client_daily_tokens` | 50,000 | Per client address per day; separates visitors who share a login |
| `ai.chat.client_questions_per_minute` | 6 | Per client address; 429 with `Retry-After` |

If a model reaches `ai.chat.max_tokens_per_answer`, Tess keeps the partial reply, shows the configured limit and suggests asking for one section at a time. HexDB sets this limit on the AI request. Jira, Confluence and other connected services have separate request limits. Incomplete tool calls are discarded.

**With an external MCP server.** A question can also read through one [external MCP connection](#external-mcp-servers). `GET /ai/chat` lists the ones the caller may choose as `mcp_connections`, each with its `state` (`ready`, `credential_needed` or `reconnect_needed`); `POST /ai/chat` takes one as `mcp_connection_id`. The answer then also has `sources`, each lookup in the lattice or at the provider, with a provider's links and the time it was read, and `complete`, which is false when a lookup failed or there was no room for it. One question makes at most three external reads, within 10 seconds and 32 KB in all. Once it has made any, it can't look anything else up, so text that came back can't start another read.

All of it is also bounded by `ai.monthly_token_budget`. Chat requests sent to a replica run on the Overseer (on the [Oracle](#the-oracle), when the lattice has one), which keeps the counters in memory (they restart with it; the monthly budget doesn't). When a limit is reached, the 429 says when it resets: the daily allowances at midnight UTC (with `Retry-After`), the monthly budget on the first of next month. A question stops offering lookups once half its allowance is spent, so the model always has room to answer with what it found.

### MCP server

`POST /mcp` serves the Model Context Protocol (Streamable HTTP, JSON responses), so external agents can read the lattice: Claude Desktop and Claude Code, or any MCP client. Connect with an API key of a user whose roles allow what the agent should see:

```bash
claude mcp add --transport http hexdb https://hexdb.example.com/mcp --header "Authorization: Bearer hxk_..."
```

The tools are the same as the chat's, and all read-only: `list_tessellations`, `describe_tessellation` (schema, indexes, text-search fields, sample field names), `query` (filter, sort, fields), `get_document`, `search` (full text), `count`, `aggregate`, and `sql` (a `SELECT` on one tessellation). An [OAuth access token](#oauth-access-tokens) works in place of the key, and MCP clients that sign in with OAuth find the provider on their own (see [MCP clients that sign in with OAuth](#oauth-access-tokens)). They run with the key's permissions, row filters and field masks, return at most 25 documents and about 24 KB, and shorten long strings. The MCP server doesn't call an AI provider (the client brings its own model) and costs no tokens here. Any hex answers (the [Oracle](#the-oracle), when the lattice has one); `GET /mcp` (an event stream) returns 405.

### A2A (Agent2Agent)

Other AI agents can delegate questions about the lattice's data to it over the [A2A protocol](https://a2a-protocol.org/) (version 1.0, JSON-RPC binding). Where MCP hands an agent the tools and lets it bring its own model, A2A hands it an answer: the lattice's own chat does the lookups and replies. It's off until an administrator turns on both `ai.chat.enabled` and `a2a.enabled`:

```bash
hexdb config set ai.chat.enabled true
hexdb config set a2a.enabled true
curl https://hexdb.example.com/.well-known/agent-card.json
curl https://hexdb.example.com/a2a -H "Authorization: Bearer hxk_..." -H "A2A-Version: 1.0" -H "Content-Type: application/json"   -d '{"jsonrpc":"2.0","id":1,"method":"SendMessage","params":{"message":{"messageId":"1","role":"ROLE_USER","parts":[{"text":"How many orders shipped last week?"}]}}}'
```

- **The agent card** (`GET /.well-known/agent-card.json`) is public, as discovery needs, and says nothing while A2A is off (404). It names one skill (questions about the data), the JSON-RPC interface at `/a2a` (its URL is built from the request's host, `https` behind TLS or a trusted proxy), bearer authentication (and the OpenID Connect provider, with [OAuth](#oauth-access-tokens) on), streaming and push notifications. The card is signed, as A2A 1.0 describes: `signatures` holds a detached JWS (EdDSA, `typ` `JOSE`) over the card's RFC 8785 canonical form without `signatures`, and its `jku` points to `GET /.well-known/jwks.json`, which publishes the key by its `kid`. The key is derived from the lattice key, so every hex signs alike and it changes when the lattice key is rotated. Properties with default values (`false`, empty lists) are left out of the card, as the signature expects.
- **Every request authenticates** with an API key, a session token or an [OAuth access token](#oauth-access-tokens) (`Authorization: Bearer`). The question runs as that user, exactly like the chat: it needs the `chat` permission, lookups use the user's read permissions, row filters and field masks, and the `ai.chat.*` limits and the monthly budget apply. Each answer is audited as `a2a.message`.
- **`SendMessage`** takes a text message (`ROLE_USER`, text parts; other parts are refused with -32005) and returns a completed task (`{"task": ...}`): the answer as an artifact and as the status message, the question and answer in `history` (`configuration.historyLength` trims it), and the model, tokens and lookups in `metadata.hexdb`. If the provider fails or a limit is reached, the task is `TASK_STATE_FAILED` with the reason. A task takes no further messages; to follow up, send a new message with the same `contextId`, and the earlier questions and answers go along as the chat's history.
- **`SendStreamingMessage`** answers the same question as Server-Sent Events (`text/event-stream`). Each event is a JSON-RPC response whose `result` holds one of: `task` (first, `TASK_STATE_WORKING`), `statusUpdate` (one per lookup the chat makes, with a message such as `Looking things up: query in 'orders'`, then the final status), and `artifactUpdate` (the answer, with `lastChunk: true`). The stream ends after the final status. The answer runs on even if the client disconnects, and the task stays readable with `GetTask`.
- **`GetTask`**, **`ListTasks`** (optionally by `contextId`) and **`CancelTask`** see only the caller's own tasks. Tasks are kept for an hour (at most 2,000), and cancelling a finished task gives -32002. `SubscribeToTask` gives -32004 (tasks finish with their answer).
- **Push notifications.** A task can have up to 10 webhooks, and HexDB POSTs the task to each when it finishes: `{"task": ...}` as `application/a2a+json`, with the config's `token` in `X-A2A-Notification-Token` and its `authentication` as `Authorization: <scheme> <credentials>`, so the receiver can check the call. Give one with the question (`"configuration": {"taskPushNotificationConfig": {"url", "token", "authentication": {"scheme": "Bearer", "credentials"}}}`), adding `"returnImmediately": true` to get the working task back at once and the answer at the webhook; or add one to an existing task with `CreateTaskPushNotificationConfig` (`{"taskId", "url", ...}`; a task that has already finished is sent right away). `GetTaskPushNotificationConfig` and `DeleteTaskPushNotificationConfig` take `{"taskId", "id"}`, and `ListTaskPushNotificationConfigs` takes `{"taskId"}`; answers never show the credentials. Webhooks must be `https` and resolve only to public addresses, checked when the config is made and again when sending (connecting to the checked address, without following redirects), so they can't be pointed at services inside your network; `a2a.push_private_networks` allows `http` and private addresses for agents on the same network. A delivery times out after 15 seconds and is tried three times (after 1 and 4 seconds) on network errors, 429 and 5xx; failures are logged. Like tasks, configs live in memory on the Overseer for an hour.
- **A2A 0.3 clients** work too: `message/send`, `message/stream`, `tasks/get`, `tasks/cancel` and `tasks/pushNotificationConfig/set`, `get`, `list` and `delete` get 0.3-shaped answers (and 0.3 webhooks receive the bare 0.3 task; `"blocking": false` works like `returnImmediately`) (`kind` fields, lowercase states and roles; stream events are `task`, `status-update` with `final`, and `artifact-update`). Other `A2A-Version` values get -32009.
- Requests to `/a2a` are forwarded to the Overseer like the chat (to the [Oracle](#the-oracle), when the lattice has one), where tasks, contexts and the chat's counters live, in memory. They aren't cut off by `limits.request_timeout_seconds`: the chat's limits bound how long an answer takes.

### The Oracle

An Oracle is a hex that does the lattice's AI work: give one hex `identity.role = "oracle"` and, while it's live, the other hexes pass it every AI question (`POST /mcp`, `/ai/chat` and `/a2a` with its tasks). The model calls, the waiting on the provider, the tool-use loop and the chat's per-user and per-address counters then stay off the hexes that hold the data, and AI traffic can be sized and scaled on its own machine.

- **It keeps no data.** An Oracle never becomes Overseer and holds none of the slices: only the system tessellations (users, roles, the configuration) replicate to it, so it can check credentials and knows the AI settings. Each lookup the model makes (`query`, `count`, `sql` and the other tools) runs on a hex that holds every slice, a replica if there is one, otherwise the Overseer, through a signed `POST /lattice/ai-tool` that names the user. That hex runs the tool as the user with their roles as they stand there (read permissions, row filters, field masks; a locked or deleted user gets nothing), and the Oracle cuts the result to size as usual. Other requests sent to an Oracle are passed to the Overseer, as a sliced replica does.
- **It doesn't count as a replica.** It isn't one of the `replication.min_acks` replicas a write waits for, a handover doesn't wait for it, and other hexes don't fetch files from it.
- **Without it, nothing stops.** When no Oracle is live, or it can't be reached, every hex answers AI questions itself, as before. A caller the Oracle doesn't know yet (a user or key created a moment ago, not replicated to it) is answered by the hex they asked.
- **Answers** carry `X-HexDB-Forwarded-To` with the Oracle's name. The dashboard's lattice card shows it as Oracle, "AI questions, no data". A2A tasks and the chat's counters live on the Oracle (in memory); the monthly budget is recorded on the Overseer as before.
- **One per lattice is the usual setup.** With more than one, every hex sends AI questions to the same one (the lowest ID), and the others take over if it's lost. Embeddings for vector indexes and AI file tagging stay on the Overseer, on the write path.

```toml
[identity]
role = "oracle"
```

`POST /ai/complete` lets plugins and scripts use the lattice's provider without a key of their own; it needs the `ai` permission (the built-in `ai` role) and its usage is recorded as `api:<login>`. A plugin gets it with `ai = true` in its manifest's `[access]` section. Settings, AI and Tess has a "Test" button and shows the month's usage; the CLI has `hexdb config ai-test` and `hexdb config ai-usage`.

### Configuration reference

| Setting | Default | Meaning |
| --- | --- | --- |
| `network.api_endpoint` | `127.0.0.1:7700` | REST, GraphQL and UI address |
| `network.discovery_endpoint` | `127.0.0.1:7702` | Lattice discovery address |
| `network.lattice_name` | generated | Hexes with the same name form a lattice |
| `network.peers` | `[]` | Other hexes' discovery endpoints |
| `network.scan_local_ports` | `true` | Also probe local ports 7702-7709 |
| `network.multicast`, `multicast_group` | `false`, `239.255.70.2:7702` | Find hexes on the local network by multicast (see [Discovery and election](#discovery-and-election)) |
| `network.discovery_interval_seconds` | 5 | Seconds between discovery rounds; failover takes three to four of them |
| `network.advertise_host` | none | The host other hexes should use, when binding 0.0.0.0 |
| `network.lattice_secret` | derived | The shared key that authenticates hexes |
| `network.previous_lattice_secrets` | `[]` | Old secrets still accepted, for rotation |
| `network.trusted_proxies` | `[]` | Proxies whose `X-Forwarded-For` is trusted |
| `identity.role` | `auto` | `auto`, `overseer`, `harvester`, `replicant` or `oracle` |
| `identity.name` | generated | The hex's name (1-64 characters); drawn and saved on the first start when empty |
| `identity.region` | `FLY_REGION`, else empty | Where the hex runs (a region code such as `iad`), shown on the dashboard; see [Regions](#regions) |
| `storage.path` | `./.hexdb` | Data directory |
| `storage.encryption_key` | required (or `[storage.key]`) | `base64:` plus 32 bytes |
| `storage.previous_encryption_keys` | `[]` | Old keys still accepted for reading (plain, or `wrapped:<provider>:<key_id>:base64:...`) |
| `storage.key.provider`, `key_id`, `wrapped` | none | A [customer-managed key](#customer-managed-keys): the storage key wrapped by AWS KMS (`aws_kms`) or Azure Key Vault (`azure_key_vault`) |
| `storage.key.check_minutes` | 15 | How often a running hex asks the key service again (0: only at start) |
| `storage.disk_mb` | 8192 | Disk budget |
| `storage.wal_sync` | `true` | fsync before acknowledging |
| `storage.wal_flush_check_frequency` | 60 | Seconds between flush checks |
| `storage.compaction_frequency` | 1800 | Seconds between compactions |
| `storage.change_history_hours`, `change_history_mb` | 24, 512 | Change history kept on disk |
| `storage.backup_path` | `backups` next to the data directory | Where backups are written; must be outside the data directory |
| `storage.trash_days` | 30 | Days a deleted document stays in the trash (0: not kept; deletes are still in the history) |
| `storage.delete_history_days` | 90 | Days the delete history keeps each delete |
| `files.uploads` | true | Accept uploads (false: refuse them with 403; stored files stay readable) |
| `files.max_file_mb` | 0 (no limit) | Largest file accepted |
| `files.trash_days` | 30 | Days a deleted file stays in the trash |
| `files.max_versions`, `version_days` | 10, 0 | Earlier versions kept per file, and for how long (0: until pushed out) |
| `files.vertex_paths` | `[]` | Six directories for the vertices' fragments (default `blobs/vertex-0` ... `vertex-5` in the data directory) |
| `files.cache_mb` | 64 | Memory for recently read chunks |
| `files.scrub_hours` | 24 | Hours between scrubs of every fragment (0: never) |
| `files.extract` | `true` | Read metadata from uploaded files |
| `files.extract_max_mb`, `extract_timeout_seconds` | 64, 30 | What extraction may read and how long it may take, per file |
| `quotas.default_mb`, `default_files` | 0, 0 | Upload quota per user (lattice configuration; 0: none; see [Upload quotas](#upload-quotas)) |
| `files.clamav_address` | empty | Where ClamAV runs, for the whole lattice: `host` or `host:port` (3310 unless given), used at once by every hex in place of `files.scan.clamd` (lattice configuration; see [Malware scanning](#malware-scanning)) |
| `files.scanning` | true | Malware scanning for the whole lattice (lattice configuration; see [Malware scanning](#malware-scanning)) |
| `sharing.enabled`, `default_days`, `max_days`, `require_password` | true, 7, 30, false | Sharing links (lattice configuration; see [Sharing links](#sharing-links)) |
| `files.sandbox`, `sandbox_memory_mb` | true, 1024 | Parse files in a restricted worker process, and its memory limit (see [the parser sandbox](#metadata-extraction)) |
| `files.scan.enabled` | true | Scan every upload for malware before it's stored (see [Malware scanning](#malware-scanning)) |
| `files.scan.clamd` | `auto` | ClamAV's daemon: `auto` (look on this machine), `tcp://host:3310`, `host:3310`, a Unix socket path, or `off` |
| `files.scan.timeout_seconds` | 300 | Seconds clamd may take for one file |
| `files.scan.max_size_mb` | 2000 | Larger files are stored as not scanned; clamd's limits must be at least this |
| `files.scan.yara_rules` | (none) | A directory of extra YARA rules, besides HexDB's own |
| `files.scan.yara_max_mb` | 128 | Larger files skip YARA-X, which reads a file into memory |
| `files.scan.rescan_hours` | 24 | Rescan stored files when signatures or rules change, at most this often (0: never) |
| `files.text_kb` | 64 | Text kept per file for full-text search |
| `files.thumbnails`, `thumbnail_px` | `true`, 320 | Image thumbnails and their size (32-2048) |
| `files.tesseract`, `ffmpeg` | `auto`, `auto` | OCR and thumbnails of formats HexDB doesn't decode itself: `auto`, a path, or `off` (see [OCR and outside tools](#ocr-and-outside-tools)) |
| `files.ocr_languages`, `ocr_pages` | `eng`, 20 | Tesseract's languages (joined with `+`), and the most pages of a scanned PDF read |
| `memory.ram_mb` | 1024 | Memory budget for documents |
| `memory.ttl_scan_frequency` | 600 | Seconds between expiry sweeps |
| `memory.vertex_integrity_check_frequency` | 300 | Seconds between vertex checks |
| `compression.compression_level` | 0 | Zstandard level (-7 to 22; 0 is the library default) |
| `security.admin_login`, `admin_email` | `hexdbadmin`, `admin@hexdb` | The first administrator |
| `security.admin_password` | empty | Generated when empty; ignored once users exist |
| `security.change_first_password` | true | The first administrator's password works for one sign-in, which chooses a new one |
| `security.session_hours` | 12 | Session lifetime |
| `security.max_failed_logins`, `lockout_minutes` | 5, 15 | Sign-in throttling |
| `security.audit_retention_days` | 90 | Audit event lifetime (0: forever) |
| `security.core_dumps` | false | Allow core dumps of the server (they hold its memory, keys included); see [masked fields in memory](#row-filters-and-field-masks) |
| `security.demo_mode` | false | Every signed-in user can view (not change) the lattice configuration, and only administrators can change passwords or MFA; for public demos |
| `tls.cert_file`, `key_file` | empty | PEM certificate chain and key; both set means HTTPS |
| `tls.ca_file` | empty | Extra CAs trusted for other hexes |
| `limits.*` | see above | Request and connection limits |
| `replication.min_acks`, `ack_timeout_ms`, `forward_writes`, `quorum` | 0, 5000, true, 0 | See [Durability options](#durability-options) |
| `replication.slicing`, `slice_copies`, `recent_changes` | true, 1, 20000 | See [Slicing](#slicing) |
| `partitioning.enabled` | false | See [Partitioning](#partitioning) |
| `partitioning.prepare_timeout_ms` | 10000 | How long a write across partitions waits for every partition to prepare before it's aborted |
| `partitioning.cut_interval_ms` | 1000 | How often partition 0's Overseer records a cut, a point consistent across all partitions (0 turns cuts off). Each cut holds commit decisions of writes across partitions for a few milliseconds; writes within one partition never wait. `GET /status/partitions` shows `last_cut_ms` on that hex |
| `partitioning.join_as` | (empty) | A label for the partition this hex is meant to form (growing a lattice). Hexes started with the same label are listed together on the Partitions page and in `GET /status/partitions` (`candidates`), and administrators are emailed once when they appear. Until a partition is formed of it, a labelled hex (or, on a split lattice, any hex the map doesn't list) holds no user data and isn't elected. An administrator forms one with **Form partition** on that page or `POST /status/partitions/form` (`{"hexes": [ids], "password": ...}`, on partition 0's Overseer): the map gains a partition of those hexes with no slices, so nothing moves yet; inserts sent to its hexes go to partition 0. A hex that held data before (an earlier replica) must start again with an empty data folder first |
| `plugins.enabled`, `registry` | true, `plugins.json` | Plugin loading |
| `plugins.require_full_sandbox` | false | Refuse to start a sandboxed process plugin when the sandbox can't be fully enforced (see [Isolation](#isolation)) |
| `functions.scripts`, `python`, `node` | true, `python3`/`python`, `node` | Script runtimes |
| `ai.api_key_env`, `model`, `base_url` | `ANTHROPIC_API_KEY`, `claude-sonnet-5-5`, Anthropic API | Pre-1.6 query advisor key, used only while the lattice configuration's `ai.provider` is `none` |
| `analyzers.<name>` | none | Custom text analyzers |
| `ui.path` | `../hexdb_admin/dist` | Built admin UI |
| `ui.notice` | empty | A short notice the admin UI shows above every page and on the sign-in screen (also returned by `GET /health`, to everyone) |
| `updates.check` | true | Ask `updates.url` for the newest release a minute after starting, then daily (see Operations) |
| `updates.url` | GitHub's latest-release API for dreaminhex/hexdb | Where to ask; anything answering with `tag_name` and `html_url` |
| `updates.control_url`, `updates.control_token` | empty | Set by HexDB Enterprise: the service that runs rolling updates, and the lattice's token for it |

## 23. Operations

```bash
curl http://localhost:7700/health                       # public: {"status": "ok"}; signed-in users also get name, role, version
curl http://localhost:7700/ready                        # public: 200 {"status": "ready"}, or 503 with the reason (see below)
curl http://localhost:7700/status                       # documents, memory, disk, operations, vertices, lattice, replication
curl "http://localhost:7700/status/history?minutes=60"  # a metrics sample every 15 s, kept for 6 hours (survives restarts)
curl "http://localhost:7700/logs?level=warn&limit=100"  # recent log records; ?after= tails, ?q= searches, ?target= filters by module
curl -X POST http://localhost:7700/flush                # write unflushed data to SSTables
curl -X POST http://localhost:7700/compact              # merge SSTables and collect unreferenced file chunks now
curl -X POST http://localhost:7700/scrub                # verify every file fragment now and repair bad ones
curl -X POST http://localhost:7700/backup -d '{"name": "nightly-1"}' -H "Content-Type: application/json"
curl http://localhost:7700/backups                      # backups in storage.backup_path
curl http://localhost:7700/plugins
curl http://localhost:7700/openapi.json                 # the REST API as OpenAPI 3.1
curl http://localhost:7700/updates                      # versions, the newest release, and a hosted lattice's rolling update
```

**Logging.** The server keeps its last 5,000 log records in memory for `/logs` and the Logs page. `RUST_LOG` sets the level for the console and the in-memory log. Writes, errors and background tasks log at info; reads at debug; refused requests at warn.

**Backups.** `POST /backup` (or `hexdb backup`, both needing the `maintenance` permission) writes a consistent copy of the data directory while the hex keeps serving reads and writes:

1. The backup holds off flushes and compaction, fixes a sequence number, rotates the WAL so every write up to that number is in a closed segment, and captures the catalog.
2. SSTables are immutable, so they're hard-linked into the backup when it's on the same file system (copied otherwise). The closed WAL segments, index snapshots and encrypted metadata are copied. File content comes along: full pack files are hard-linked (or copied), each vertex's current pack is copied up to its length, and garbage collection waits meanwhile. A backup's file content is in `blobs/vertex-<n>/`; with `files.vertex_paths` set, point those paths at the backup's folders to restore it.
3. The backup is built in `<name>.partial/` and renamed when complete, with a plaintext `backup.json` manifest (time, sequence number, file count, and what it covers; no names or data).

Writes continue throughout, but flushes wait until the backup finishes; with hard links that's moments. `GET /backups` (or `hexdb backup --list`) lists backups. A backup name may contain letters, digits, `-` and `_`; without one, the name is the time and sequence number. **Lattice or hex.** A backup copies the data of the hex it runs on. By default it's a backup of the whole lattice (`scope=lattice`): it runs only on a hex that holds all of it, an Overseer that isn't rebuilding or a replica that keeps every slice and is caught up, and only if every chunk of file content its documents reference is on that hex. Sent to a replica without all of it (a sliced replica behind a load balancer, say), the request is passed to the Overseer, which takes the backup and answers (`X-HexDB-Forwarded-To` names it; the backup is in the Overseer's `storage.backup_path`). A hex that should hold everything but doesn't right now answers 503 rather than write a partial backup. `POST /backup?scope=hex` (`hexdb backup --hex`) backs up whatever the hex it's sent to holds. The answer and the manifest say what a backup covers: `scope`, `role`, `slices` (of the 64), `missing_file_chunks` and `complete`. File garbage collection waits for the whole backup, so no chunk a backed-up document references can be removed while it runs. A backup request waits for the backup however long it takes (the request timeout doesn't apply). A backup runs to the end even if its request times out or the caller goes away, and a second backup waits for it. Each one is audited as `maintenance.backup`: a failed one with outcome `failed` and the error, so the audit log says whether a backup whose answer never arrived was written.

Restoring: stop the hex (or start a new one), point `storage.path` at the backup folder (or copy it into the data directory), and start it with the same encryption keys. Recovery replays the copied WAL on top of the SSTables, exactly as after a crash at the backup's sequence number. The restored data gets a new change history ID, so replicas take a full sync from it and plugins start at its end, rather than mistaking it for the original's history.

Hard-linked backups share disk blocks with the live data, so they don't protect against losing the disk: copy backup folders to other storage. Back up `storage.encryption_key` separately too; the data is useless without it. A Replicant is another option: a live copy you can back up while it's stopped.

**Point-in-time restore.** A backup is a copy at the moment it runs, on the lattice's own machines. With continuous shipping on, the Overseer also keeps a copy off the lattice, in any S3-compatible store (AWS S3, Cloudflare R2, Backblaze B2, Google Cloud Storage's interoperability API, MinIO, RustFS, Tigris), from which the lattice can be rebuilt as it was at any moment within the retention window. Set it in the lattice configuration (Settings, Backups or `hexdb config set`; the secret is write-only):

```bash
hexdb config set backup.continuous.endpoint https://s3.us-east-1.amazonaws.com
hexdb config set backup.continuous.bucket my-lattice-backups
hexdb config set backup.continuous.access_key_id AKIA...
hexdb config set backup.continuous.secret_access_key ...
hexdb config set backup.continuous.enabled true
```

- **What goes up.** Under `<prefix>/history/<history ID>/` (`backup.continuous.prefix`, default the lattice's name); a new Overseer after a failover ships under its own history, starting with a base at once. Each pass first closes the open WAL segment when it holds writes and was opened `max_lag_seconds` ago or more, so no acknowledged write waits longer than `backup.continuous.max_lag_seconds` (60) to be shipped, then uploads, in this order:
  - `packs/vertex-<n>/<pack file>`: file content, a sealed pack once, the open one as its new bytes each pass (`<pack file>.<offset>`);
  - `catalog/<time>-<n>.hxe`: a copy of the catalog each time it changed (tessellations, indexes, schemas), so a restore to a later moment has definitions made after its base;
  - `wal/<first>.<previous>.<length>.wal`: every closed WAL segment, named after its first sequence number, the previous segment's and its own length, so a restore can tell a gap;
  - `base/<sequence>/<n>`: every `base_hours` (24), a lattice backup without its file content, under numbered names, and last its sealed index (`index.hxe`: each file's name, length and SHA-256). A base is usable once its index is there;
  - `state.hxe`: what's shipped, and the latest moment every commit up to which is in the store (with its file content and catalog changes): the latest moment a restore can prove.
- **What the store sees.** Every object is encrypted with the storage key, so the store never sees a document, a field, a tessellation or index name, a file's name or content, or a key. It does see: the object names above (the prefix, so the lattice's name unless you set one; history IDs; sequence numbers of WAL segments and bases; pack file names and vertex numbers; when each catalog change was saved), inside packs, the plaintext fragment headers every chunk has on disk (chunk ID, lengths, key ID, fragment hash; see the table above); every object's size; and when each is uploaded and deleted, so roughly how much is written and when.
- **Who ships.** The Overseer, every few seconds, at low priority; a hex that doesn't hold the whole lattice doesn't. While shipping is on, no WAL segment is pruned before it's in the store: retired segments go to the archive even with `storage.change_history_hours = 0`, and the archive's limits wait for the shipper.
- **Retention.** `backup.continuous.retention_days` (7). Older bases are deleted except the newest one older than the window, with the segments only they needed; a pack's objects go once garbage collection removed the pack from the lattice before the oldest kept base. Histories of earlier Overseers are removed when nothing in them is newer than the window.
- **Status.** `GET /backups/continuous` (the `maintenance` permission) shows the store, the newest shipped sequence number, the last pass, the oldest moment a restore can reach, the last base, the last error, and since when passes have been failing. The dashboard's Point-in-time restore card shows the same. When shipping has failed for 10 minutes, administrators are alerted once on every alert channel (see [Alert channels](#alert-channels)) and it's audited as `backup.continuous_failing`; when it works again, `backup.continuous_recovered`.

To restore, on any machine with the lattice's storage key (`storage.encryption_key` in the configuration, as for any restore) and the store's credentials in the environment (`HEXDB_S3_ACCESS_KEY_ID` and `HEXDB_S3_SECRET_ACCESS_KEY`, or `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`; with none, the machine's AWS identity for an AWS S3 endpoint):

```bash
hexdb restore --endpoint https://s3.us-east-1.amazonaws.com --bucket my-lattice-backups \
  --until 2026-11-23T14:05:00Z --to /var/lib/hexdb-restored
```

For a single partition, omitting `--until` restores the latest moment the store proves. A later `--until` is refused. The restore takes the newest base shipped at or before the target, replays the WAL through the last complete commit at or before that moment, and includes every pack shipped in that history. Garbage collection removes unused chunks written later.

For a [split lattice](#partitioning), `--until` sets the latest acceptable time for a common restore point (a cut). If partition 0 stopped shipping before that time, HexDB reports the earlier time its history can prove and searches for a cut at or before it. The restore still requires every partition to have shipped its exact position in the cut. If no common cut is available, the restore fails.

HexDB checks each base file's length and SHA-256 against the sealed index, the chain of WAL segments from the base to the newest one, and each pack's length. Anything missing or different stops the restore. HexDB builds each folder in a staging area and moves it into place only when complete. Each restored folder gets a history of its own. Point `storage.path` at it and start the hex, as with a restored backup.

**Checking that a backup restores.** A backup nobody has restored is a hope. `hexdb verify-backup <backup folder>` proves one, on any machine with the lattice's configuration (for its storage key): it checks every file against the sealed list the backup keeps (`contents.hxe`, since 2.8: each file's name and length), opens a copy of the folder as a hex, offline, so recovery replays the backup's WAL on its SSTables exactly as a real restore would, checks that recovery reaches the backup's sequence number, reads every document of every tessellation and every chunk of file content back (each is authenticated as it's decrypted, so a changed byte shows), and deletes the copy. The backup itself isn't changed: SSTables are hard-linked into the copy (nothing writes into one) and everything else is copied. It exits with an error and lists the first 20 problems unless everything matched; `--json` prints the report. For a point-in-time history, `hexdb restore ... --check` does the same on the folder it just rebuilt (the store already proves each file against the base's index).

**The restore drill.** Every `backup.drill.every_days` (7; 0 turns it off), each hex that holds backups runs that check on its newest one by itself: as a separate process of its own binary, at low priority, with the hex's configuration passed on a pipe. A backup that doesn't restore is audited (`backup.verify_failed`), sent to the alert channels and emailed to administrators. The copy needs free space for everything but the SSTables (they're linked); without it the drill is skipped and audited (`backup.drill_skipped`), tried again a day later, and three skips in a row are raised like a failure. `GET /backups/drill` shows the last drill and when the next is due; `POST /backups/drill` starts one now (both need the `maintenance` permission).

**The history drill (opt-in).** With point-in-time restore set up, `backup.drill.history = true` also proves the shipped history restores, on the same schedule: one hex (the Replicant with the lowest ID, else a Harvester, else the Overseer) restores the newest moment into a scratch folder beside its backups, in a separate low-priority process, reads it back as `hexdb restore --check` does, and deletes it. Failures are raised like the backup drill's. It's off by default because it costs money: every drill downloads the whole history from the bucket, and the store bills its owner for that download (egress); Settings, Backups and the dashboard say so while it's on. It needs free disk about the size of the data. `POST /backups/drill/history` runs one now on the hex you ask; `GET /backups/drill` shows the last one (`history`) and whether this hex is the one that runs them (`history_here`).

**Upgrades.** Stop the hex, replace the binaries and the UI, and start it. Data in older formats is read and rewritten by compaction. In a lattice, upgrade replicas first, then the Overseer. A failover moves the Overseer role while it's down.

**Knowing when to upgrade.** A minute after starting, then daily, each hex asks GitHub for the newest HexDB release (`updates.url`; a plain GET that sends nothing about the hex). `GET /status` reports it as `updates`, and each hex's version is in `network.lattice.hexes`. The first time a hex sees a release newer than its own, it logs a warning and records an `update.available` audit event. The admin UI's dashboard shows every hex's version, marks those that need an update (a newer release, or newer hexes beside them) and says which release is available, with its notes. `updates.check = false` turns the check off, for hexes without internet access; the dashboard still marks hexes behind the rest of the lattice. When a newer release is out, the Overseer also emails administrators once per version (the security review's recipients; it needs outbound email), with the release's highlights and a link to its notes, and records `update.notified`; `updates.notify = false` turns that off.

**Updating from the admin UI (2.8).** When a newer release is out, administrators see it on the dashboard and get an email; both lead to the **Updates** page (under System in the sidebar; the email links to it when `oauth.resource` holds the lattice's public address). The page shows the release, each hex's version and how it will be moved, and the Update button. The Overseer updates the lattice one hex at a time, Replicants first, the Overseer last after handing its role over, waiting after each until it's back on the new release and caught up. How each hex is moved depends on how it runs:
- **A binary something restarts** (the systemd unit, the Windows service, or `hexdb start -s`, which runs `hexdb supervise`), installed in a folder the hex can write to: it downloads its platform's archive from the GitHub release, checks it against `SHA256SUMS` and that file's signature with HexDB's release key (see [SECURITY.md](SECURITY.md)), renames its binaries and UI to `*.previous`, puts the new ones in place, and stops with exit code 75 so its supervisor starts the new version. A download that doesn't verify is refused. To go back, stop the hex and rename the `*.previous` files back. `updates.self_update = false` turns this off for hexes deployed by your own pipeline.
- **A Fly.io Machine** with `updates.fly_token` set in the lattice configuration (a deploy token for the app: `fly tokens create deploy`): the Overseer moves it to the release's image (`updates.image`, default `ghcr.io/dreaminhex/hexdb`) with the Fly Machines API.
- **HexDB Enterprise**: the hosting service, as below.
- **Anything else** (Docker, Kubernetes, a package install such as the Debian package): the rollout waits at that hex, up to a day, and shows the command to run (`docker compose pull && docker compose up -d`, `helm upgrade ... --set image.tag=<version>`, the package manager), then continues once it's back on the new release.

**Emergency releases.** A release can be marked an emergency in its signed manifest (`release.json`), for a critical vulnerability or data at risk. When the Overseer finds one, it verifies the manifest with HexDB's release key, records `update.emergency`, emails administrators and sends a critical alert to every alert channel, and 30 minutes later starts the same rolling update on its own (as `emergency`). Hexes that can't update themselves wait for an operator, with their commands on the dashboard. `updates.emergency_auto = false` (in `hexdb.toml` on the Overseer) keeps the email and the alert but starts nothing. Only a manifest signed with the release key can mark an emergency, so whoever controls a mirror or `updates.url` can't start one.

**Rolling updates (HexDB Enterprise).** A hosted lattice updates itself from the Updates page: an administrator presses **Update to** the release the hosting service offers, and the Overseer updates the lattice one hex at a time. For each replica (Replicants first), it has the hosting service move the hex's machine to the new release, then waits until the hex is back on it and caught up (up to 15 minutes) before going on. Then it hands its own role over: it stops taking writes (they get 503 with a retry hint for a few seconds), waits until every replica has applied everything it published, and stops being a candidate, so the next election picks an updated hex. Last, its own machine is updated, and it rejoins as a replica. Reads keep working throughout. A step that fails stops the rollout, leaves the remaining hexes on their version and says why; the Updates page and the dashboard show the progress hex by hex, and every step is in the audit trail (`update.started`, `update.hex`, `update.done`, `update.failed`). `GET /updates` reports the version, the newest release, what the hosting service offers and the rollout (any hex answers, by asking the Overseer); `POST /updates/rollout` starts one. Both need an administrator. The hosting service only ever moves the lattice's own machines, and only to the release it deploys.

**Crashes and restarts.** Every write is in the write-ahead log before it's acknowledged, so a crash (a kill, a power cut, a panic that ends the process) loses nothing acknowledged: the next start replays the log. Something has to start it again:
- `hexdb start -s` runs the server under a small supervisor (`hexdb supervise`, in the same log) that restarts it after a crash: at once, then waiting longer (up to 60 s) while it keeps crashing soon after starting, and not at all after five crashes in ten minutes. It doesn't restart a server that `hexdb stop` stopped (even with `--force`), that exited cleanly, or whose first start failed (a bad configuration or a taken port: `hexdb start` reports it). `hexdb start -s --no-restart` runs the server alone.
- The systemd unit restarts on failure, with the same crash-loop limit (`StartLimitBurst=5` in 10 minutes). `docker-compose.yml` uses `restart: unless-stopped`, and Fly.io restarts crashed machines.

A hex that didn't shut down cleanly leaves its runtime file behind, and the next start reports the crash: a warning in the log, a `server.recovered` audit event, and `restarts` in `/status`: `unclean_shutdowns`, and for the last ones when the crashed process started, its PID and version, its last panic (message, source location and thread, from `last-panic.json`), how it exited if the supervisor saw it, the supervisor's restart count, and how long storage took to open. The last 20 reports are kept in `crashes.json` in the data directory. `panics_since_start` counts panics the process survived. A request that panics fails. A background task that panics (flushing, compaction, replication, discovery, triggers, schedules, streams, extraction, a plugin's runner, ...) is started again, after 1 s and then waiting longer (up to 60 s) while it keeps panicking; `tasks` lists each task with its `restarts`, `last_panic` and whether it's `running`, and the overview page shows a notice, and `supervised` says whether `hexdb supervise` runs it.

**Readiness.** `GET /ready` (2.3.3 and later) answers 503 `{"status": "not_ready", "reason": ...}` while a hex shouldn't get traffic: a replica that hasn't copied the lattice's data yet, or is copying it again (a full sync), and a new Overseer collecting slices after a failover. Otherwise it answers 200 `{"status": "ready"}`. Point a load balancer's readiness or health check at it, and keep liveness on `/health`, which answers as soon as the process is up. On Fly.io, use it as the `http_service` check's `path`: Fly then sends no requests to a hex that is still copying (until then it answers sign-ins with 401 and reads of new documents with 404, since it doesn't have them yet). A first sync of a large lattice can take longer than `fly deploy` waits for a check, so add a new hex with `fly machine clone` rather than a deploy.

**Monitoring.** Use the `@sinks/otlp` plugin for metrics, a logs plugin for logs, and the audit trail for security events. `/status` is suitable for health checks that need more than `/health`.

**Benchmarks.** `cargo run --release -p hexdb_bench` (`-- quick` for smaller data sets and no failover) measures a machine: binary sizes, compression and encryption speed, vertex repair, reads and writes, queries, memory and disk per document, large documents, crash recovery and failover. It writes its report to `bench/results/<system>-full.md` (or `-quick.md`); the published reports are there too. To see whether a new version is faster or slower, compare two `hexdb_api` binaries on one machine:

```bash
cargo run --release -p hexdb_bench -- compare <A hexdb_api> <B hexdb_api> [rounds] [--only single,lattice,queues]
```

Each round runs every scenario on a fresh server from each binary in turn, alternating which goes first, so drift on the machine falls on both alike. `single` loads and queries orders on one hex; `lattice` runs three hexes with writes acknowledged by two replicas (`replication.min_acks = 2`), writing alone and then while files download from the Overseer and through a sliced replica (first-byte latency, MB/s, every byte checked, the replica's peak memory); `queues` drains a queue with and without a dashboard polling its counts. The report gives p50/p95/p99 latencies pooled over rounds, throughput as the median of rounds with its range, memory, and the errors: only successful operations count, and a run with any failed request is reported as invalid and exits with an error. The three hexes share one machine, so the lattice scenario shows what synchronous acknowledgements and relayed downloads cost, not what network latency between zones adds. Numbers from different machines, or from a machine doing other work, aren't comparable.

## 24. Drivers

| Language | Folder | Install |
| --- | --- | --- |
| JavaScript / TypeScript | [drivers/node](drivers/node) | `npm install @dreaminhex/hexdb` (Node.js 18+, Deno, Bun, browsers) |
| Python | [drivers/python](drivers/python) | `pip install hexdb` (3.9+, no dependencies) |
| .NET | [drivers/dotnet](drivers/dotnet) | `dotnet add package HexDB.Client` (.NET 8+) |
| Entity Framework Core | [drivers/dotnet/HexDB.EntityFrameworkCore](drivers/dotnet/HexDB.EntityFrameworkCore) | `dotnet add package HexDB.EntityFrameworkCore` (.NET 10 with EF Core 10, or .NET 8 with EF Core 9) |
| ODBC | [drivers/odbc](drivers/odbc) | Release archives (`odbc/`), or `cargo build --release -p hexdb_odbc` |
| JDBC | [drivers/java](drivers/java) | `com.dreaminhex:hexdb-jdbc` from Maven Central, or the release's `hexdb-jdbc-<version>.jar` (Java 11+, no dependencies) |

The Node.js, Python and .NET drivers each cover:
- documents, queries, counts, aggregations and upserts;
- deletes by filter (`deleteWhere`, with `all`, a dry run and `expect`) and updates by filter (`updateWhere`, which needs `all` to run without a filter), the delete history, restoring and purging;
- transactions and idempotency keys;
- the change feed;
- streams with consumer groups;
- functions and GraphQL;
- files: `files(name)` (`Files(name)` in .NET) uploads (resumable from 16 MB), downloads by path or ID (whole, streamed or a byte range), lists folders, searches, and handles versions, the trash, thumbnails and re-extraction.

The Entity Framework Core provider and the ODBC and JDBC drivers, described below, build on them or on SQL. The three client drivers authenticate with an API key or a login, and retry 429 and 503 for reads and for writes that carry an idempotency key. Package names are as published by the release workflow. See [drivers/README.md](drivers/README.md) for examples and how to run their tests.

### Connection URIs

Every driver, and the VS Code extension, accepts one connection URI, so the same string works everywhere:

```text
hexdb://[login[:password]@]host[:port][/path][?option=value&...]
hexdbs://...
```

- **Scheme.** `hexdb://` connects over HTTP, by default on port 7700. `hexdbs://` connects over HTTPS, by default on port 443. Plain `http://` and `https://` URLs still work wherever they did.
- **Credentials.** A login and password before the host sign in with `POST /auth/login`. Percent-encode characters such as `@`, `:` and `/` in them (`p@ss` is `p%40ss`). Accounts with MFA need an API key instead.
- **Host.** One host: a name, an IPv4 address, or an IPv6 address in brackets. Any hex of a lattice serves reads and passes writes to the Overseer, so point the URI at a name that reaches several hexes (Fly.io's `<app>.fly.dev`, a load balancer, round-robin DNS) rather than listing them.
- **Path.** A path is kept as the base of every request, for a HexDB behind a reverse proxy at a prefix (`hexdbs://example.com/hexdb`).

| Option | Meaning |
| --- | --- |
| `apiKey` | An API key (`hxk_...`), a session token, or an OAuth access token, sent as `Authorization: Bearer`. Not together with a login |
| `timeout` | Seconds to wait for each request, a positive integer |
| `pageSize` | Rows per request for drivers that page through results (ODBC, JDBC, and Entity Framework, which caps it at 1,000), 1 to 10,000 |
| `caFile` | A PEM file of certificates to trust for HTTPS, where the driver supports it (Python, ODBC, JDBC) |

Option names ignore case. A driver ignores options it doesn't use, so one URI can be shared by tools in different languages. A URI that has no host, more than one host, a port outside 1 to 65535, a fragment, a login together with `apiKey`, or an option value that isn't valid is refused with an error naming the problem.

```text
hexdb://127.0.0.1:7700?apiKey=hxk_...
hexdbs://analyst:s3cret%21@db.example.com
hexdbs://hexdb-playground.fly.dev?timeout=10
```

Where each driver takes it:

| Driver | Use |
| --- | --- |
| JavaScript | `new HexDB("hexdbs://...")`, or `HexDB.connect(uri)`, which also signs in |
| Python | `HexDB("hexdbs://...")` signs in when the URI has a login |
| .NET | `new HexDBClient("hexdbs://...")`, or `await HexDBClient.ConnectAsync(uri)`, which also signs in |
| Entity Framework Core | `options.UseHexDB("hexdbs://...")` |
| ODBC | `Driver={HexDB};Server=hexdbs://...`; keys in the connection string win over the URI's |
| JDBC | `jdbc:hexdbs://...` (or `jdbc:hexdb://`); properties win over the URI's options |

Keep credentials out of URIs that are logged or committed: give the URI without them and pass the API key separately, or read the whole URI from an environment variable. The test vectors every driver checks against are in [drivers/testing/connection-uris.json](drivers/testing/connection-uris.json).

### Entity Framework Core

`HexDB.EntityFrameworkCore` (in [drivers/dotnet/HexDB.EntityFrameworkCore](drivers/dotnet/HexDB.EntityFrameworkCore)) is an EF Core provider built on `HexDB.Client`: for EF Core 10 on .NET 10, and EF Core 9 on .NET 8 (both out of the one package). Install it with `dotnet add package HexDB.EntityFrameworkCore` and configure a context:

```csharp
public class Order
{
    public string Id { get; set; } = null!;   // leave null: a ULID is generated on Add
    public string Customer { get; set; } = "";
    public double Total { get; set; }
    public OrderStatus Status { get; set; }
    public List<string> Tags { get; set; } = new();
}

public class ShopContext : DbContext
{
    public DbSet<Order> Orders => Set<Order>();

    protected override void OnConfiguring(DbContextOptionsBuilder options) =>
        options.UseHexDB("http://127.0.0.1:7700", Environment.GetEnvironmentVariable("HEXDB_API_KEY"));
}

await using var db = new ShopContext();
await db.Database.EnsureCreatedAsync();          // creates the tessellations
db.Orders.Add(new Order { Customer = "ada", Total = 12 });
await db.SaveChangesAsync();
var big = await db.Orders.Where(o => o.Total > 10).OrderByDescending(o => o.Total).Take(20).ToListAsync();
```

`UseHexDB(url, apiKey, o => ...)` takes two options: `o.HttpClient(client)` to supply your own `HttpClient`, and `o.PageSize(n)` (1 to 1000, default 500), which sets how many documents each request reads. `UseHexDB("hexdbs://...")` takes a [connection URI](#connection-uris) instead; its `pageSize` is capped at 1000 and `o.PageSize(n)` overrides it (`UseHexDB(uri, null, o => ...)`).

**Mapping.**
- Each entity type is a tessellation, named after its `DbSet` property (or the class name). Override it with `modelBuilder.Entity<T>().ToTessellation("name")`.
- Each property is a document field of the same name. Override it with `.Property(x => x.P).ToJsonProperty("name")`.
- The key is the document's `id`, so it must be a single `string` or `Guid` property.
  - A `string` key left `null` gets a new ULID when the entity is added. EF Core only generates a value when the key holds its default, so initialize string keys to `null!`, not `""`.
  - A `Guid` key is stored as the ULID with the same 128 bits.
- Property types:
  - numbers, strings, booleans, enums (stored as numbers);
  - `DateTime`, `DateTimeOffset`, `DateOnly`, `TimeOnly`, `TimeSpan`, `Guid`, `byte[]`;
  - arrays, lists and string-keyed dictionaries of those;
  - `JsonNode` and `JsonElement` for free-form JSON.
- Value converters apply as usual.
- `decimal` is stored as a JSON number, which the server reads as a 64-bit float, so it keeps about 15 significant digits.
- **Inheritance** (table-per-hierarchy): a hierarchy shares its root type's tessellation, and a discriminator field (`Discriminator`, or as configured) names each document's type. Querying a derived type's `DbSet`, or `OfType<T>()`, filters on the discriminator values of that type and its subtypes; each document is read as its own type.
- **Owned types** (`OwnsOne`, `OwnsMany`) are stored inside the owner's document: a nested object or an array of objects, named after the navigation (`.ToJsonProperty("name")` on the owned navigation renames it). Owned types may own types. They have no `id` of their own and are always loaded with their owner. Filters can use their properties: `Where(i => i.Billing.City == "Oslo")` becomes a filter on `Billing.City`.

**Queries.** LINQ is translated into one `_query` request: filters, sorting and paging run on the server. Results come back a page at a time and are tracked and identity-resolved like any EF Core query. Supported:
- `Where`, with:
  - `==`, `!=`, `<`, `<=`, `>`, `>=`, `&&`, `||`, `!`;
  - null checks and boolean properties;
  - `string.Contains`, `StartsWith`, `EndsWith`, `Equals` and `string.IsNullOrEmpty`;
  - `list.Contains(x.P)` (becomes `$in`) and `x.Tags.Contains(value)` (an array element);
  - `EF.Property(x, "P")`.
- `OrderBy`, `ThenBy`, and their `Descending` forms. String sorting is ordinal (case-sensitive).
- `Skip` and `Take`.
- `First`, `Single`, `Count`, `LongCount` and `Any`, with or without a predicate.
- `Find`.
- `Select`: the projection runs on the client, after the documents are read.
- `AsNoTracking`, async execution, and `ToQueryString()`, which describes the HexDB request.

A query HexDB can't answer throws `InvalidOperationException` instead of loading the tessellation and filtering in memory. This covers, for example:
- method calls such as `ToUpper()` in a filter;
- `Sum` and other aggregates (use the client's `AggregateAsync`);
- `GroupBy` and `Join`;
- `Where` after `Skip`, `Take` or `Select`.

**Relationships.** One-to-many and one-to-one relationships between entity types work as in EF Core: navigations, foreign key properties (stored as fields), fixup when you add a graph, and cascade deletes of the dependents you've loaded. HexDB doesn't enforce foreign keys. Declare the foreign key field as a [parent link](#parent-links-and-cascading-deletes) in the dependent tessellation's schema to have the server cascade (or restrict, or detach) too, including dependents that weren't loaded.
- `Include`, `ThenInclude`, string includes (`Include("Books.Reviews")`) and `AutoInclude` load related entities. Each included navigation is one more query on the related tessellation per page of results, with the page's keys in an `$in` filter, so index the foreign key fields you include by.
- Tracked queries connect entities through EF Core's change tracker; `AsNoTracking` queries connect them directly, in both directions.
- Filter and sort on foreign key properties (`Where(b => b.AuthorId == id)`), not through navigations: `Where(b => b.Author.Name == "...")` would need a join and throws.

**Saving.** `SaveChanges` sends every added, modified and deleted document as one `POST /transactions`, so the save is atomic: if one operation fails, none apply.
- Added entities are inserted, with their owned entities.
- Modified entities are patched with only the changed properties; a property set to `null` removes the field. A changed owned navigation is written whole: its object, or its array.
- Deleted entities are deleted.

**Transactions.** `BeginTransaction` groups several `SaveChanges` into one HexDB transaction: each save's operations wait, `Commit` sends them all atomically (up to 1,000 operations), and `Rollback`, or disposing the transaction without committing, discards them. Reads inside the transaction don't see its own uncommitted writes, and a concurrency conflict surfaces at `Commit` as `DbUpdateConcurrencyException`. Transactions don't nest.

Concurrency tokens (`[ConcurrencyCheck]` or `.IsConcurrencyToken()`) become an `if_match` precondition on their original values. A document changed or deleted since it was read raises `DbUpdateConcurrencyException`. Any other refusal, such as a unique-index conflict, raises `DbUpdateException` with HexDB's status and message.

**Database operations.**
- `EnsureCreated` creates the model's tessellations; existing ones are kept.
- `EnsureDeleted` drops them.
- `CanConnect` checks `/health`.
- Indexes, schemas and permissions aren't created from the model. Set them up through the API, the CLI or the admin UI.

**Not supported yet.**
- Many-to-many skip navigations: map the join entity, with a navigation to each side.
- Filtered includes (`Include(a => a.Books.Where(...))`), and navigations inside server-side filters and sorts.
- Complex types (`ComplexProperty`): use owned types.
- Table-per-type and table-per-concrete-type inheritance (table-per-hierarchy works).
- Composite keys.
- Migrations.

### ODBC

The ODBC driver ([drivers/odbc](drivers/odbc)) lets applications that read data through ODBC (reporting tools, spreadsheets, pyodbc, R) query HexDB. It sends SQL to [`POST /sql`](#10-sql) over HTTP or HTTPS, so it supports what HexDB's SQL supports: `SELECT`s with joins, subqueries, `UNION`, `WITH` and expressions, and [`DELETE ... WHERE`](#deleting-with-sql), whose deleted rows `SQLRowCount` reports (-1 after a `SELECT`). A prepared `DELETE` has no result columns and runs only on `SQLExecute`, never while a tool describes it. `SQLGetInfo` reports those capabilities, so tools that read them can send joins and functions to the server. Permissions, row filters and field masks apply as for any other client.

Build it with `cargo build --release -p hexdb_odbc` (release archives include it in `odbc/`), then register it:
- **Windows:** run `drivers/odbc/install-windows.ps1` from an elevated PowerShell.
- **Linux and macOS:** add it to unixODBC's `odbcinst.ini`.

Then connect with a connection string or a DSN:

```text
Driver={HexDB};Server=http://127.0.0.1:7700;ApiKey=hxk_...
```

**Connection keys.**
- `Server` and `ApiKey` (or `UID` and `PWD` to sign in) are the essentials. `Server` can be a [connection URI](#connection-uris) (`Server=hexdbs://...`; brace it if it contains `;`), whose credentials and options fill in the keys the connection string doesn't give.
- `PageSize` sets rows per request (default 1,000).
- `MaxStringLength` sets the size reported for text columns (default 4,000).
- `Timeout` sets seconds per request (default 60).
- `CAFile` gives certificates to trust for HTTPS.

**Behavior.**
- **Types.**
  - Booleans are reported as `SQL_BIT`, integers as `SQL_BIGINT`, other numbers as `SQL_DOUBLE`, and text as `SQL_WVARCHAR`.
  - Objects and arrays are `SQL_WLONGVARCHAR` holding JSON.
  - A column's type comes from the tessellation's schema when there is one, otherwise from the first page of results.
- **Catalog.** Tessellations are tables in no catalog or schema, and `id` is each one's primary key.
- **Escapes.** ODBC escape sequences for dates and timestamps become string literals, `{fn ...}` becomes the function call, and `{oj ...}` becomes the join inside it.
- **Cursors.** Forward-only and read-only.

See [drivers/odbc/README.md](drivers/odbc/README.md) for installation on each platform, every connection key, conversions and limits.

The driver is tested with pyodbc through unixODBC on Linux and through the Windows driver manager (in CI). Desktop tools such as Excel and Power BI haven't been tested with it yet.

### JDBC

The JDBC driver ([drivers/java](drivers/java)) is for Java tools and applications: DBeaver, IntelliJ and DataGrip, Spark, reporting tools, and plain JDBC code. Like the ODBC driver, it sends SQL to [`POST /sql`](#10-sql), so permissions, row filters and field masks apply. It needs Java 11 or later and has no dependencies.

```java
Connection db = DriverManager.getConnection("jdbc:hexdb://127.0.0.1:7700?apiKey=" + System.getenv("HEXDB_API_KEY"));
```

- **URLs and properties.** `jdbc:` followed by a [connection URI](#connection-uris): `jdbc:hexdb://host:port` (HTTP, port 7700 by default) or `jdbc:hexdbs://host` (HTTPS). `?ssl=true` and `jdbc:hexdb:https://host:port` still work. Credentials come from the URI or the `apiKey`, or `user` and `password`, properties, which win over the URI's; `caFile`, `pageSize` and `timeout` likewise. Before 2.3.3, `jdbc:hexdb://host` without a port meant port 80.
- **Deletes.** `executeUpdate`, `executeLargeUpdate` and `execute` run a [`DELETE ... WHERE`](#deleting-with-sql) and return (or `getUpdateCount` gives) the rows it deleted; `executeQuery` refuses a `DELETE`, and `executeUpdate` anything else, before sending it (SQLSTATE 07000). Insert and update through the REST API or a client library. A `DELETE` without `WHERE` is refused (it needs the API's `all`).
- **Behavior.** Results are forward-only and read-only, fetched a page at a time. Types and the catalog follow the ODBC driver: booleans, `BIGINT`, `DOUBLE`, `VARCHAR`, and JSON text for objects and arrays; tessellations are tables in no catalog or schema, with `id` as the primary key. JDBC escape sequences are rewritten like ODBC's. There are no transactions: autocommit stays on, and `commit` and `rollback` do nothing.

See [drivers/java/README.md](drivers/java/README.md) for every property, conversions, errors and limits.

## 25. FAQ

**How do I choose between `_update`, a transaction and a function?**
- `_update` applies one merge patch to everything a filter matches.
- A transaction combines different operations with preconditions.
- A function saves either one (or a script) under a name with parameters, so clients don't repeat it.

**Why did my write return 503 but the data is there?** With `replication.min_acks` set, the write committed on the Overseer, but not enough replicas confirmed within `ack_timeout_ms`. Retry with the same idempotency key to be safe.

**Why can't I name a tessellation `settings`?** API routes use that name. Reserved names include `auth`, `audit`, `backup`, `backups`, `triggers`, `settings`, `join`, `streams`, `functions`, `schedules`, `analyzers`, `schemas`, `sql`, `config`, `changes`, `logs`, `plugins`, `lattice`, `status`, `health`, `deletes`, `blocklist`, `ai` and `ui`. Names starting with `_` are reserved too, and `users` and `roles` are taken by system tessellations. Routes added since 2.0 (`queues`, `shares`, `mcp`, `quarantine`, `users`, `roles`, `updates`, `a2a`, `ready`, `security`, `retire`) can't be new tessellation names either, but a tessellation an earlier version created under one of them stays usable through SQL, GraphQL and transactions.

**A replica is far behind or keeps re-syncing.**
1. Check the Logs page on the replica, filtered by `hexdb_core::replication`.
2. If the Overseer's change history doesn't reach back to the replica's position, the replica takes a full sync; raise `change_history_hours` or `change_history_mb`.
3. After a failover, a full sync from the new Overseer is expected.

**I changed `encryption_key` and the server won't start.** Put the old key in `storage.previous_encryption_keys`; see [Encryption at rest](#encryption-at-rest).

**Two hexes don't see each other.** Check that:
- they share `lattice_name` and the lattice key (or the same storage key, without a `lattice_secret`);
- each can reach the other's discovery port;
- `peers` lists them;
- `advertise_host` is set when they bind `0.0.0.0`.

Discovery failures are logged under `hexdb_core::network`.

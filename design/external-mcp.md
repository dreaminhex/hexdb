# External MCP connections for Tess (3.3)

Status: approved 2026-12-28. The transport and credential storage are built; see [Progress](#progress). The maintainer's decisions are at the end.

This note takes the 3.3.0 handoff spec ("External MCP connections and Playground demos", updated 2026-12-28 with the Atlassian demo data) and fits it to the code as it stands. Where it departs from that spec, it says so and why.

## What it does

A user asks a question in Tess and picks one external connection, such as Jira. The model can look things up in the lattice, as now, and can also make a few approved reads from that provider as that user. The answer lists local records and external sources separately, and says so when an external source couldn't be read.

It is read-only and off by default. Remote tools are never offered through HexDB's own `/mcp` or A2A. Nothing on the storage path (startup, writes, WAL, replication, backups, health probes) makes an external call.

## The shape of it

```text
browser -> any hex -> Tess coordinator (the Oracle if one is live, otherwise the Overseer)
                          |-- local lookup  -> as now (on an Oracle: POST /lattice/ai-tool, replicas first)
                          `-- remote lookup -> the Overseer, once
                                                 policy -> credential -> pinned HTTPS -> projection
```

**Every remote call runs on the Overseer** (partition zero's, on a split lattice). Tess already runs there when there's no Oracle. When there is one, the Oracle sends the request over a new signed route, `POST /lattice/mcp-read`, with the user, connection, operation and arguments. This has three benefits:

- The Overseer is the only hex that can write, and refreshing an OAuth token is a write: most providers replace the refresh token each time. One place to refresh means two hexes never race and invalidate the user's grant.
- Rate limits, daily caps and the kill switch have one place to count and check.
- The Oracle never opens a credential, and gets back only the projected result (see [The Oracle](#the-oracle)).

The cost to the Overseer is a few waiting sockets, with a fixed limit on how many. Local lookups on the Oracle try a second hex on failure. Remote ones must not, because the first call may have reached the provider.

The Overseer loads the user's current roles for every call and trusts nothing else in the request, as `/lattice/ai-tool` does.

## Where the code goes

| Piece | Place | Notes |
| --- | --- | --- |
| Manifests, policy, projection, stored records | `hexdb_core/src/mcp_client/` | No network code in the policy part, so it can be tested alone. |
| Transport | `hexdb_core/src/mcp_client/transport.rs` | Tested against a simulated server over real HTTP (`hexdb_tests/src/mcp_mock.rs`), so it needs no trait to be replaced by. |
| Outbound OAuth | `hexdb_core/src/mcp_client/oauth.rs` | New. `oauth.rs` today only validates inbound tokens. |
| Destination checks | `hexdb_core/src/egress.rs` | Exists: public addresses only, pinned DNS, no redirects, no userinfo. Used for metadata, token and tool requests alike. |
| Tess | `hexdb_api/src/agent.rs` | Remote operations are added inside the chat, not to `tools()`. |
| Signed route from the Oracle | `hexdb_api/src/oracle.rs` | Next to `/lattice/ai-tool`. |
| Admin routes | `hexdb_api/src/routes.rs` | `/integrations/mcp/...`, beside the existing integration routes. |
| Admin UI | `hexdb_admin/src/pages/integrations.tsx` | An "MCP Servers" tab. |

`tools()` also serves the inbound MCP endpoint, and `answer()` also serves A2A. So the connection is a separate argument that only `POST /ai/chat` passes, and a test checks that neither of the other two ever lists or runs a remote operation.

## Client library

`rmcp`, the official Rust SDK, for the protocol only, pinned to exactly 3.17.1: Apache-2.0, the same reqwest 0.13 HexDB uses, protocol revisions from 2024-11-05 to 2026-07-28. That range matters: the current revision has no handshake or sessions, while some vendors still document older ones that need both. Its `chrono` feature stays off, since HexDB keeps that crate out.

**It passed the check, with our own HTTP layer around it.** Left to its defaults, it does repeat a tool call: when an older server says the session expired, it starts a new session and sends the call again. So:

- That recovery is off, and so is reopening a broken stream (the `GET` it would use is refused).
- Each tool call gets one permit, which its request uses up. A second request for the same call is refused before the network, whatever a later version of the library does.
- The library limits each streamed event; we also limit the whole answer (1 MiB, 1,000 events).
- One deadline covers the conversation, from the name lookup to the last answer.
- Its errors and log lines quote the server. Errors become fixed codes, and its log lines are dropped whatever `RUST_LOG` says, because playground visitors can read the log.

HexDB speaks 2026-07-28, 2025-11-25, 2025-06-18 and 2025-03-26. An older server, with the separate event stream, is refused as unsupported.

An upgrade of `rmcp` is a change to review, not a routine bump: the transport tests must pass, and how it reports errors must be read again.

OAuth stays ours, because token storage, destination checks and refresh are tied to the lattice.

## What is stored

The runtime uses three system tessellations. Native Slack and HubSpot records retain their existing format.

**`_integrations_mcp_connections`**, one per connection: id, provider, label, endpoint, resource scope (for example one Jira site and its allowed projects), roles that may use it, approved operations with their schema fingerprints, enabled, revision, daily cap, last test time and result.

**`_integrations_mcp_grants`**, one per connection and user: the sealed credential, granted scopes, expiry, credential version and state (`connected` or `reconnect_needed`). A shared credential is a grant marked as shared, which only an administrator can create. Credentials are sealed with the lattice keys, as integration credentials are now, and bound to their connection and user so a sealed value can't be moved to another record.

**`_integrations_mcp_usage`** holds the UTC day and call count for each connection. This counter survives a failover. The 30-call rolling minute window is local to the active Overseer and restarts on promotion.

**One way to configure it.** Every provider's credential, Atlassian's service account included, is entered in the admin UI or the management API and stored sealed here. There are no `HEXDB_MCP_*` environment variables, on the playground or anywhere else: this replaces the settings in section 9.1 of the spec. Administrators configure the Atlassian demo scope explicitly. Demo mode also checks it against the fixed public allowlist in the runtime.

**Kinds of credential.** None (Microsoft Learn), a bearer token (GitHub), client credentials (an Atlassian service account: ID and secret, exchanged for a short-lived token kept in the Overseer's memory only), and OAuth sign-in. A client-credentials grant is always shared: everyone the connection allows sees whatever that account can see. The admin UI says so, and customer connections default to each user's own sign-in.

**Rotation and audit.** Replacing a credential raises its version, which drops cached tokens. Creating, replacing, revoking and using a credential are audited: who, which connection, which version, never the value.

**No way to read one back.** Plaintext isn't returned by any query, export, log, script, plugin or diagnostic endpoint. Grant records contain ciphertext wherever a document can be seen.

A sign-in in progress (state, PKCE verifier) lives in the Overseer's memory for 10 minutes. If the Overseer changes in that time, the user starts again.

**Failover.** A refreshed token is stored before it's used. If an Overseer dies before a new refresh token reaches a replica, the provider will refuse the old one. The grant then becomes `reconnect_needed`; it is never retried in a loop.

**Restore.** A restored lattice holds old tokens, and using them could sign out the original lattice's users. Restoring disables every MCP connection and marks its grants `reconnect_needed`, next to the hold that already stops outbound deliveries. They stay so until an administrator reauthorizes them.

**Removing access.** Deleting a user or connection deletes its grants. Locking a user, removing the role or pausing the connection takes effect on the next call. Deleting also revokes the token at the provider where it supports that, and reports it if that fails.

## A remote call, step by step

1. Check the switches: `integrations.mcp.enabled` (off by default), then the connection's own.
2. Load the user. They need the chat permission and one of the connection's roles.
3. Check that the operation is approved and its tool's schema fingerprint still matches. A changed or renamed tool is refused until an administrator reviews it.
4. Check the arguments (below) and build the request from the manifest's fields only.
5. Take the user's grant, refreshing it first if needed, under a lock per grant.
6. Call once, outside every engine lock.
7. Keep only the manifest's result fields, cut them to size, and attach the source: provider, resource, link, time read.
8. Audit the user, connection, operation, outcome, duration, size and correlation ID. Never the arguments, the content or the tokens.

### Arguments are the way data could leak

A model that has read local records and then writes a request to another company can carry those records out, and text planted in a record could tell it to. The spec relies on "existing" data-loss (DLP) rules here. **HexDB has none**, so the arguments themselves have to be narrow:

- **Identifiers** (`PAY-1042`, a page ID, a release tag) must match the manifest's strict pattern and fall inside the connection's scope. They may come from a local record, since joining the two is the point.
- **Free text** (a Microsoft Learn search) may use only words from the user's current question. The server checks this; it isn't left to the model.
- Nothing else is accepted. An operation needing any other kind of argument isn't approved in 3.3.

Provider descriptions and results are data, never instructions. HexDB writes the tool descriptions the model sees. The server decides which links may be shown.

### What the user sees

`POST /ai/chat` takes an optional `mcp_connection_id`. The answer keeps its present fields and adds, only when a connection was chosen:

```json
{
  "complete": false,
  "sources": [
    {"kind": "local", "tessellation": "incidents", "ok": true},
    {"kind": "external", "provider": "atlassian", "operation": "jira.issue", "resource": "PAY-1042",
     "links": [], "retrieved_at": null, "ok": false, "code": "mcp_reauthorization_required"}
  ]
}
```

The server sets `complete`, not the model. Today's `steps` echo each lookup's input; for remote ones they name only the operation and resource.

`GET /ai/chat` lists the connections the caller may use, and the UI shows the picker only from that list. This also covers rolling upgrades: a hex on 3.2 rejects unknown chat fields, but it never lists a connection, so the UI never sends one.

The picker says that what is read goes to the lattice's AI provider, and names it.

### Limits

The spec's limits stand (3 calls, 3 s to connect, 10 s in all, 1 MiB per response, 200 tools), with two corrections:

- **Evidence size.** The spec allows 32 KiB per question. With today's defaults (20,000 tokens and 6 lookups a question) Tess gives each lookup about 5.7 KB, so three remote ones get about 17 KB. The smaller limit applies. Remote calls count toward the 6.
- **Disconnects.** A closed stream cancels the wait on a provider. Tess still accounts for the model tokens it spent. The remote budget remains ten seconds.

## OAuth

Authorization code with PKCE S256, one-time state, exact callback, and the checks MCP now requires of clients: the `resource` parameter and the issuer (`iss`).

- **Client identity.** This implementation requires a client ID registered with the vendor by an administrator. Automatic registration and client metadata documents are outside the current implementation.
- **Callback address.** It's built from the lattice's configured public address (`email.link_url`), never from the request's host. Without one, sign-in is refused with that reason. Bearer tokens and anonymous access still work.
- **Finishing sign-in.** The static callback page returns the response to its same-origin opener. The initiating session must POST the code, issuer and state to the Overseer. The access log records the path without the query.

## Who can read what

Checked against every reader before release, playground visitors included:

| Item | Administrator | Integrations permission | User of the connection | Demo visitor |
| --- | --- | --- | --- | --- |
| Label, provider, state | yes | yes | yes | no |
| Endpoint, scope, roles, approved operations | yes | yes | no | no |
| Someone else's grant (that it exists, expiry) | yes | no | no | no |
| Tokens | no one | no one | no one | no one |

A person with the integrations permission can pause a connection but not widen it, as for Slack and HubSpot.

### The Oracle

System tessellations replicate to the Oracle, so it holds the sealed MCP credentials, as it already holds the sealed Slack and HubSpot ones. Holding a credential and using one are different things here:

- **Replication is encrypted, and unchanged.** The Oracle receives ciphertext, in the same records as every other hex.
- **Use is the Overseer's alone.** Opening a credential, refreshing a token and calling a provider check the hex's role first and refuse on an Oracle. It asks the Overseer over the signed route and gets back only the projected, permission-filtered result.

**What this does not protect against.** The Oracle has the same lattice key as every other hex, so the refusal is a rule in HexDB's code, not cryptographic isolation. Someone who controls the Oracle's process or its disk and key can open what it stores. An operator should protect it like any other hex.

Keys per role, so that an Oracle couldn't open these records at all, are possible future hardening. They need a change to replication and key handling that isn't part of 3.3.

Regression tests, in stage 3: on an Oracle, opening an MCP credential fails; a question answered there makes the provider see one call, from the Overseer; and neither the credential nor any field left out of the projection appears in what the Oracle receives or logs.

## Playground demos

The spec puts `POST /playground/mcp/demo` in HexDB. It stays in the website instead, whose server functions already stand between visitors and the playground:

- **HexDB** gets one general route, `POST /integrations/mcp/connections/{id}/read`: run one approved operation without a model, through the same policy and client as Tess. Administrators use it as the explicit read test. The website's server calls it for live demos.
- **The website** owns the scenario IDs, fixtures, comparison code, badges, 5-minute cache and per-visitor limit. A visitor sends only a scenario ID.
- **The shared cap** on provider calls (per minute and per day) is the connection's own, counted on the Overseer. A failover resets the per-minute count; the daily count is stored.

So no demo code ships to self-hosted users, and simulated scenarios can't call a vendor because they never leave the website. The playground's visitor role isn't given any connection.

The website's functions share no memory, so the limit per visitor is approximate. The Overseer enforces the daily allowance for each connection. Use one connection per demo provider.

All eight demos start simulated. The spec's limits on what a live one may read stay: the Atlassian scenario reads KAN-7 and page 425985 and nothing else, returns the issue's status and the two approved steps, and fails closed if the page differs.

## Providers: what was checked

Vendor documentation reviewed on 2026-12-28. See [the runtime contract](mcp-runtime-contract.md) for test results and remaining checks.

| Provider | Sign-in | State |
| --- | --- | --- |
| Microsoft Learn | none | Anonymous live search returned three official links on 2026-12-28. |
| GitHub | read-only personal token | Whether it needs a Copilot subscription wasn't found. |
| Atlassian | Client credentials for a service account (v2 endpoint only), OAuth, or an API token if the organization's administrator allows it | `getJiraIssue` and `getConfluenceContent` are documented; their parameters aren't. **Cost to check before going live:** one page lists single lookups as free, another says MCP calls use credits, and pay-as-you-go is on by default. The read-only service account exists (2026-12-28), with the four scopes the spec names. |
| Linear | OAuth or API key; has a read-only endpoint | Documents an older protocol revision. |
| Supabase | OAuth; has a read-only option | |
| Notion | OAuth | A workspace administrator may block connections. |
| Sentry | OAuth only | Can be limited to one project by URL. |
| Stripe | OAuth or a restricted key | No read-only option found. |

All eight presets ship. Five of them (Stripe, Notion, Sentry, Supabase, Linear) are tested only against fixtures, because a vendor's real tool names and schemas come from `tools/list`, which needs an account. They're labeled "Contract tested". If the real tools don't match the manifest, that operation stays off and says so; nothing is guessed.

## Order of work

Each stage is reviewable alone, and none starts until the one before it passes.

1. **Transport.** A mock MCP server, the transport and the library check above. *Done when* the offline tests cover both protocol families, pagination, JSON and SSE, oversized and malformed replies, 429, timeouts, and a dropped connection that isn't replayed.
2. **Policy and Tess, with Microsoft Learn.** Connections, roles, approval and fingerprints, arguments, projection, audit, the Oracle route, switches and the read route. *Done when* a real question combines a local record with a Learn result, with and without an Oracle; a restricted user gets neither; and an outage gives `complete: false`.
3. **Stored credentials: GitHub by token, Atlassian by client credentials.** Per-user and shared grants, sealing, rotation, restore, failover and the Oracle tests. *Done when* GitHub works with no provider-specific code outside its manifest, Atlassian's section 9 contract passes offline against the snapshot, and removing access on either side denies the next call.
4. **OAuth sign-in, and the other five presets.** *Done when* two people with different rights at a provider and in HexDB each get only their own results.
5. **Admin UI and Custom servers.** Custom starts with no approved operations. The UI can be built against the fixtures in parallel with stages 2 to 4.
6. **Playground demos and release.** Live only for providers that passed. Before the release: an upgrade from 3.2 with the network blocked, and throughput, latency and idle memory against 3.2 with the feature off.

The runtime branch includes the 3.2.6 changes to peer connections from `main`.

Not in 3.3: remote writes, more than one connection per question, scheduled imports over MCP, stdio servers, keys per hex role. MCP servers on private networks aren't supported either; `integrations.private_networks`, off by default, applies to this client too, for a relay or a test.

## Progress

- **Stage 1, 2026-12-28: done.** `hexdb_core/src/mcp_client/transport.rs`, tested by `hexdb_tests/tests/mcp_client.rs` against `hexdb_tests/src/mcp_mock.rs`. Nothing calls it yet, so the server behaves as before. No live server has been called. The Atlassian snapshot from the spec is in `hexdb_tests/fixtures/mcp/`; the shape of the answers around it is ours until a real one has been seen.
- **Stage 3's credential storage, 2026-12-28: done, ahead of stage 2** at the maintainer's request. `hexdb_core/src/mcp_client/store.rs` (connections, sealed credentials, the one place they're opened) and `token.rs` (a service account's access tokens), with the management API under `/integrations/mcp` and `integrations.mcp.enabled`, off by default. Tested by `hexdb_tests/tests/mcp_connections.rs`, which includes an Oracle: asked to use a credential, it hands the request to the Overseer, and the provider sees that one call. Providers so far: Microsoft Learn, GitHub, Atlassian, Custom. No live provider has been called, and no approved operations exist yet, so Tess can't use a connection.

- **Admin UI and demos, 2026-12-28: built, checked against a made-up API only.** The MCP servers tab limits, tests and approves reads; Ask has the *Also read from* picker and shows sources. Custom servers take limits per tool, and OAuth providers an application and a sign-in. The website has all eight demos, simulated and off by default, with fixed live reads ready for GitHub, Atlassian and Microsoft Learn. Run against the runtime (3ad0471) with Microsoft Learn: setup, test, approval and a read in the admin UI, and the website's live demo with a non-admin key. The rest ran against a made-up API.
- **OAuth sign-in doesn't complete in a browser: open, runtime.** Seen with Chromium against the real server on 2026-12-28. Two causes, both on the callback page (`mcp_callback` in `hexdb_api/src/integrations.rs`):
  1. `security_headers` (`hexdb_api/src/auth.rs`) replaces the page's `Content-Security-Policy` with `default-src 'none'`, so its script never runs, and the code stays in the address bar. Let that one path keep its own policy, preferably with a hash or a script file rather than `'unsafe-inline'`.
  2. Every response carries `Cross-Origin-Opener-Policy: same-origin`, so once the window has been to the provider, `window.opener` is null and `postMessage` has nowhere to go. Send the same object on `new BroadcastChannel("hexdb-mcp-oauth")` instead. It reaches same-origin tabs only, and the code is bound to its session and `state`. The admin UI already listens there and ignores any other `state`. Keep the opener policy as it is.

  A test should load the callback through the real server and check the policy it's sent with; the present one calls `finish` directly.

## Decisions (maintainer, 2026-12-28)

1. **Presets:** all eight plus Custom, labeled by how each was tested.
2. **Demos:** all eight, simulated until each live connection passes its own test.
3. **Sealed credentials on the Oracle:** accepted, never opened there, and documented as a rule in the code rather than cryptographic isolation. Keys per role may come later.
4. **Credential storage:** sealed in the lattice for every provider, set in the admin UI or the API. No environment variables. The Atlassian service account is ready; the maintainer enters it in the admin UI once this is built.
5. **Who builds it:** superseded the same day. Codex builds the Rust runtime (`features/3.3.0-runtime`); Claude Code builds the admin UI, the website demos and the operator documentation (`features/3.3.0-ui`, and `features/external-mcp-demos` in the website). The interface between them is [the runtime contract](mcp-runtime-contract.md), on the runtime branch.
6. **GitHub:** `https://api.githubcopilot.com/mcp/x/repos/readonly`, for the demo limited to one repository and `get_latest_release`. The read-only token exists.
7. **Atlassian demo:** still KAN-7 and page 425985 only. Confluence now has 13 demo pages; the others, among them the walkthrough (65958) and the manual guide (295123), aren't on the allowlist. No more seeding.
8. **Credentials** are entered by hand in the finished admin UI. Until then live authentication is Pending, not passed.
9. **Name:** the agent this note calls Ask is **Tess** from 3.3.0, shown as "Ask Tess". Routes, permissions and settings keep their names (`/ai/chat`, `chat`, `ai.chat.*`).

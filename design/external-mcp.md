# External MCP connections for Ask (3.3)

Status: proposal, 2026-12-28. Nothing is built. The decisions at the end are the maintainer's and are still open.

This note takes the 3.3.0 handoff spec ("External MCP connections and Playground demos") and fits it to the code as it stands. Where it departs from that spec, it says so and why.

## What it does

A user asks a question in Ask and picks one external connection, such as Jira. The model can look things up in the lattice, as now, and can also make a few approved reads from that provider as that user. The answer lists local records and external sources separately, and says so when an external source couldn't be read.

It is read-only and off by default. Remote tools are never offered through HexDB's own `/mcp` or A2A. Nothing on the storage path (startup, writes, WAL, replication, backups, health probes) makes an external call.

## The shape of it

```text
browser -> any hex -> Ask coordinator (the Oracle if one is live, otherwise the Overseer)
                          |-- local lookup  -> as now (on an Oracle: POST /lattice/ai-tool, replicas first)
                          `-- remote lookup -> the Overseer, once
                                                 policy -> credential -> pinned HTTPS -> projection
```

**Every remote call runs on the Overseer** (partition zero's, on a split lattice). Ask already runs there when there's no Oracle. When there is one, the Oracle sends the request over a new signed route, `POST /lattice/mcp-call`, with the user, connection, operation and arguments. This has three benefits:

- The Overseer is the only hex that can write, and refreshing an OAuth token is a write: most providers replace the refresh token each time. One place to refresh means two hexes never race and invalidate the user's grant.
- Rate limits, daily caps and the kill switch have one place to count and check.
- The Oracle never opens a credential.

The cost to the Overseer is a few waiting sockets, with a fixed limit on how many. Local lookups on the Oracle try a second hex on failure. Remote ones must not, because the first call may have reached the provider.

The Overseer loads the user's current roles for every call and trusts nothing else in the request, as `/lattice/ai-tool` does.

## Where the code goes

| Piece | Place | Notes |
| --- | --- | --- |
| Manifests, policy, projection, stored records | `hexdb_core/src/mcp_client/` | No network code in the policy part, so it can be tested alone. |
| Transport | `hexdb_core/src/mcp_client/transport.rs` | Behind a small trait of ours, so a mock server can replace it. |
| Outbound OAuth | `hexdb_core/src/mcp_client/oauth.rs` | New. `oauth.rs` today only validates inbound tokens. |
| Destination checks | `hexdb_core/src/egress.rs` | Exists: public addresses only, pinned DNS, no redirects, no userinfo. Used for metadata, token and tool requests alike. |
| Ask | `hexdb_api/src/agent.rs` | Remote operations are added inside the chat, not to `tools()`. |
| Signed route from the Oracle | `hexdb_api/src/oracle.rs` | Next to `/lattice/ai-tool`. |
| Admin routes | `hexdb_api/src/routes.rs` | `/integrations/mcp/...`, beside the existing integration routes. |
| Admin UI | `hexdb_admin/src/pages/integrations.tsx` | An "MCP Servers" tab. |

`tools()` also serves the inbound MCP endpoint, and `answer()` also serves A2A. So the connection is a separate argument that only `POST /ai/chat` passes, and a test checks that neither of the other two ever lists or runs a remote operation.

## Client library

Use `rmcp`, the official Rust SDK, for the protocol only. Checked on 2026-12-28 (3.17.1): Apache-2.0, Rust 1.88, the same reqwest 0.13 HexDB uses, and protocol revisions from 2024-11-05 to 2026-07-28. That range matters: the current revision has no handshake or sessions, while some vendors still document older ones that need both.

Its HTTP client is replaceable, and the built-in one enforces response size limits. It also reconnects streams and can start expired sessions again, which could repeat a call.

Stage 1 must show that it can run with our pinned, no-redirect client, with the size limits on, and with a dropped connection never causing a second `tools/call`. If it can't, we write a small client of our own behind the same trait: `tools/list`, `tools/call`, JSON and request-scoped SSE. The version is pinned exactly.

OAuth stays ours in either case, because token storage, destination checks and refresh are tied to the lattice.

## What is stored

Two new system tessellations. The Slack and HubSpot connection record isn't reused: it holds one shared credential and a background user, while this needs a credential per person.

**`_integrations_mcp_connections`**, one per connection: id, provider, label, endpoint, resource scope (for example one Jira site and its allowed projects), roles that may use it, approved operations with their schema fingerprints, enabled, revision, daily cap, last test time and result.

**`_integrations_mcp_grants`**, one per connection and user: sealed tokens, granted scopes, expiry, credential version and state (`connected` or `reconnect_needed`). A shared credential is a grant marked as shared, which only an administrator can create. Tokens are sealed with the lattice keys, as integration credentials are now, and bound to their connection and user so a sealed value can't be moved to another record.

A sign-in in progress (state, PKCE verifier) lives in the Overseer's memory for 10 minutes. If the Overseer changes in that time, the user starts again.

**Failover.** A refreshed token is stored before it's used. If an Overseer dies before a new refresh token reaches a replica, the provider will refuse the old one. The grant then becomes `reconnect_needed`; it is never retried in a loop.

**Restore.** A restored lattice holds old tokens, and using them could sign out the original lattice's users. Restoring disables every MCP connection and marks its grants `reconnect_needed`, next to the hold that already stops outbound deliveries.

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
     "url": null, "retrieved_at": null, "ok": false, "code": "mcp_reauthorization_required"}
  ]
}
```

The server sets `complete`, not the model. Today's `steps` echo each lookup's input; for remote ones they name only the operation and resource.

`GET /ai/chat` lists the connections the caller may use, and the UI shows the picker only from that list. This also covers rolling upgrades: a hex on 3.2 rejects unknown chat fields, but it never lists a connection, so the UI never sends one.

The picker says that what is read goes to the lattice's AI provider, and names it.

### Limits

The spec's limits stand (3 calls, 3 s to connect, 10 s in all, 1 MiB per response, 200 tools), with two corrections:

- **Evidence size.** The spec allows 32 KiB per question. With today's defaults (20,000 tokens and 6 lookups a question) Ask gives each lookup about 5.7 KB, so three remote ones get about 17 KB. The smaller limit applies. Remote calls count toward the 6.
- **Disconnects.** The spec cancels when the client goes away. Ask deliberately finishes, so that its tokens are counted. That stays; the 10-second limit bounds the remote part.

## OAuth

Authorization code with PKCE S256, one-time state, exact callback, and the checks MCP now requires of clients: the `resource` parameter and the issuer (`iss`).

- **Client identity.** Dynamic registration is deprecated in the current MCP revision. The order is: a client ID the administrator registered with the vendor; then a client metadata document served by the lattice, if the vendor accepts one and can reach the lattice; then dynamic registration, for vendors that still need it.
- **Callback address.** It's built from the lattice's configured public address (`email.link_url`), never from the request's host. Without one, sign-in is refused with that reason. Bearer tokens and anonymous access still work.
- **Finishing sign-in.** The spec has the callback complete the exchange. A browser redirect carries no HexDB session, so an attacker could finish their own sign-in in someone else's browser. Instead the callback opens the admin UI, which posts the code and state with the user's session, and the Overseer checks it's the user who started. The access log must drop the callback's query string.

## Who can read what

Checked against every reader before release, playground visitors included:

| Item | Administrator | Integrations permission | User of the connection | Demo visitor |
| --- | --- | --- | --- | --- |
| Label, provider, state | yes | yes | yes | no |
| Endpoint, scope, roles, approved operations | yes | yes | no | no |
| Someone else's grant (that it exists, expiry) | yes | no | no | no |
| Tokens | no one | no one | no one | no one |

A person with the integrations permission can pause a connection but not widen it, as for Slack and HubSpot.

**The Oracle.** The spec wants no credentials stored there. All system tessellations replicate to it, so it would hold the sealed grants, as it holds sealed Slack and HubSpot credentials today. It also has the lattice key. Keeping them off it would mean changing replication, and would add little: a compromised Oracle could use that key to ask another hex for them. The proposal is to leave replication alone, never open them there, and document it (decision 3).

## Playground demos

The spec puts `POST /playground/mcp/demo` in HexDB. The proposal is to keep it in the website, whose server functions already stand between visitors and the playground:

- **HexDB** gets one general route, `POST /integrations/mcp/connections/{id}/read`: run one approved operation without a model, through the same policy and client as Ask. Administrators use it as the explicit read test. The website's server calls it for live demos.
- **The website** owns the scenario IDs, fixtures, comparison code, badges, 5-minute cache and per-visitor limit. A visitor sends only a scenario ID.
- **The shared cap** on provider calls (per minute and per day) is the connection's own, counted on the Overseer. A failover resets the per-minute count; the daily count is stored.

So no demo code ships to self-hosted users, and simulated scenarios can't call a vendor because they never leave the website. The playground's visitor role isn't given any connection.

## Providers: what was checked

Vendor documentation read on 2026-12-28. No live call has been made.

| Provider | Sign-in | State |
| --- | --- | --- |
| Microsoft Learn | none | Best first target. No published rate limit found. |
| GitHub | read-only personal token | Whether it needs a Copilot subscription wasn't found. |
| Atlassian | OAuth, or an API token if the organization's administrator allows it | **The $0 plan is unproven.** Free-site access wasn't found, a verified business domain is mentioned, and two pages disagree on whether single lookups use paid credits. |
| Linear | OAuth or API key; has a read-only endpoint | Documents an older protocol revision. |
| Supabase | OAuth; has a read-only option | |
| Notion | OAuth | A workspace administrator may block connections. |
| Sentry | OAuth only | Can be limited to one project by URL. |
| Stripe | OAuth or a restricted key | No read-only option found. |

**This is the largest departure from the spec.** It asks for eight presets in 3.3.0, five of them tested only against fixtures. A vendor's real tool names and schemas come from `tools/list`, which for those five needs an account. Without one the fixtures are guesses, and the preset may fail for the first customer who tries it. The proposal is to ship a preset only after one real read has succeeded.

## Order of work

Each stage is reviewable alone, and none starts until the one before it passes.

1. **Contract and transport.** Response examples and fixtures, a mock MCP server, the transport and the library check above. *Done when* the offline tests cover both protocol families, pagination, JSON and SSE, oversized and malformed replies, 429, timeouts, and a dropped connection that isn't replayed.
2. **Policy and Ask, with Microsoft Learn.** Connections, roles, approval and fingerprints, arguments, projection, audit, the Oracle route, switches and the read route. *Done when* a real question combines a local record with a Learn result, with and without an Oracle; a restricted user gets neither; and an outage gives `complete: false`.
3. **GitHub, by token.** Per-user and shared grants, sealing, restore and failover. *Done when* a second real server works with no provider-specific code outside its manifest, and removing access on either side denies the next call.
4. **OAuth, with Atlassian.** Preceded by a check with a real free site. *Done when* two people with different Jira and HexDB rights each get only their own results.
5. **Admin UI and Custom servers.** Custom starts with no approved operations. The UI can be built against stage 1's fixtures in parallel with stages 2 to 4.
6. **Playground demos and release.** Live only for providers that passed. Before the release: an upgrade from 3.2 with the network blocked, and throughput, latency and idle memory against 3.2 with the feature off.

3.2.6 changes how hexes connect to each other and isn't on `main` yet. This branch merges it before stage 2, which adds a route between hexes.

Not in 3.3: remote writes, more than one connection per question, scheduled imports over MCP, MCP servers on private networks, stdio servers.

## Decisions needed

1. **Presets in 3.3.0.** Proposed: Microsoft Learn, GitHub, Atlassian (if its check passes) and Custom; the other five follow one at a time in 3.3.x, each after a real read. The alternative is all eight now, five of them untested against the real service.
2. **Demos for providers that haven't shipped.** Proposed: leave them out until their preset ships. The alternative is to show all eight, with those five marked "Simulated, connector not yet available".
3. **Sealed credentials on the Oracle.** Proposed: accept, as for Slack and HubSpot today, and document it. The alternative is a replication change to keep them off it.
4. **Who builds what.** The spec suggests Codex for the runtime and Claude for the UI, demos and operator documentation, each reviewing the other. Stage 1 is the contract between them, so one of them must own it.

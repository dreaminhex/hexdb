# Tess and external MCP servers in 3.3.0

The management API uses `/integrations/mcp/connections`. A POST creates a disabled connection. PATCH requires its current `revision`. Requests use JSON. The catalog at `GET /integrations/mcp/providers` supplies preset endpoints and authentication choices. The runtime accepts credentials only through the write-only credential API or the sign-in flow.

## Connection scopes

Use `resources`, an array of distinct strings. An empty list grants no resource-specific reads. No server or site is selected from a chat prompt.

| Provider | Resources for the hosted demonstration | Operation and input |
| --- | --- | --- |
| GitHub | `["dreaminhex/hexdb"]` | `github.latest_release` with `{"repository":"dreaminhex/hexdb"}` |
| Atlassian | `["site:hexdb.atlassian.net","cloud:f4e70953-9c71-44c4-a22f-44596c690863","jira:KAN-7","confluence:294916/425985"]` | `jira.issue` with `{"issue":"KAN-7"}` and `confluence.page` with `{"page":"425985"}` |
| Microsoft Learn | `[]` | `learn.search` with `{"query":"Azure retry guidance"}` |

GitHub uses the fixed read-only repository endpoint. An Atlassian connection needs one site hostname and one cloud ID. Jira keys and Confluence space/page pairs are independent allowlists. Each public Atlassian lookup returns only `{"status":"To Do"}` or `{"steps":["Check the confirmation queue depth","Verify the payment processor status"]}` in `content`. The website must require both successful reads before displaying a combined live result.

## Private Atlassian reads in 3.3.2

The Admin UI matches a question to one eligible source and previews the choice.
The API still requires `mcp_connection_id` for external reads. Chat status lists
usable operations and granted Atlassian identifiers for that principal. Shared
demo visitors have no such choices. Only authenticated administrators using
Tess may use private Atlassian grants on a demo lattice. The direct demo read
route retains its exact two-resource checks even on a connection with more grants.

| Resource | Operation and input | Provider request |
|---|---|---|
| `board:2` | `jira.board` with `{"board":"2"}` | `getJiraBoardIssueData` with fixed open-status filter, board and backlog, summary and status |
| `space:TEAM` or `space:123` | `confluence.space` with `{"space":"TEAM"}` or `{"space":"123"}` | Resolve a key with `getConfluenceSpace` if needed, then `listConfluenceContent` for current pages |

Each operation returns up to 50 items. A space read may include a uniquely
named or numbered page in that listing if the administrator separately approved
`confluence.page`. Check its returned space again. Recheck authority before
and after each provider request. A fixed read may use Atlassian's `executeRead`
envelope. Neither callers nor the model can select nested operation names,
send JQL, or supply arbitrary inputs. Changes to the approved tool schema
require review. All calls in one such operation share a deadline.

## Reviewing a read

1. PUT a credential at `/{id}/credential`. For a shared service account use `kind=client_credentials`, `shared=true`, `client_id` and `client_secret`. GitHub accepts `kind=bearer` and `token`. Shared credentials require an administrator. Do not persist the form or send its contents to telemetry.
2. POST `/{id}/test` checks connectivity. POST `/{id}/discover` lists reviewed operations with `id`, `title`, `tool`, `state`, `fingerprint` and `says_read_only`. Neither calls a business tool.
3. After review, PATCH `/{id}` with `revision`, `resources`, `operations` (an array of `{id,fingerprint}`), `calls_per_day` and `enabled`. A missing, incompatible or changed schema blocks that read.
4. POST `/{id}/read` with `{"operation":"jira.issue","input":{"issue":"KAN-7"}}`. Inspect `code` before consuming the bounded `content`, `links` and `retrieved_at` (UTC epoch milliseconds). A provider failure has a fixed code and no content.
5. GET `/ai/chat` advertises `mcp_connections` and `ai_provider` when available. Each choice lists its `auth` mode. Offer personal sign-in for `auth: "oauth"` even when the same provider supports other credentials. POST accepts one optional `mcp_connection_id`. The answer adds `complete` and `sources` only when a connection was chosen, including the final streaming event.

All live demonstrations remain disabled until the operator validates the matching connection. Never send a browser-supplied URL, identifier or prompt through the public demo handler.

## Delegated sign-in

Use `auth: "oauth"` on the connection. An administrator stores a registered application with `PUT /integrations/mcp/connections/{id}/credential` using `{"kind":"oauth","shared":true,"client_id":"…","client_secret":"…"}`. The client secret is optional for public clients. This supplies the application identity only. Each user signs in separately.

POST `/integrations/mcp/connections/{id}/oauth/start` returns `authorization_url`. Open that URL in a popup. Register the exact HTTPS URL formed from `email.link_url` and `/integrations/mcp/oauth/callback` with the vendor. Listen on the same-origin `hexdb-mcp-oauth` BroadcastChannel before navigating. The callback sends `{type:"hexdb-mcp-oauth",code,state,iss}` directly to the opener if it still exists, or over the channel if browser isolation detached it. Verify the type and exact pending state on both paths, plus the origin and window for direct messages. A missing code or issuer means sign-in failed. Close the listener and POST just `{code,state,iss}` to `/integrations/mcp/connections/{id}/oauth/finish` in the initiating session. Never log, store or render these values. Restart after a failover, credential change or ten-minute timeout.

| Provider | Resource example | Operation | Input field |
| --- | --- | --- | --- |
| Stripe | `sandbox:in_demo` | `stripe.invoice` | `invoice` |
| Notion | `0123456789abcdef0123456789abcdef` | `notion.page` | `page` |
| Sentry | `org/project/BUG-27` | `sentry.issue` | `issue` |
| Supabase | `development:abcdefghijklmnopqrst` | `supabase.tables` | `project` |
| Linear | `BUG-27` | `linear.issue` | `issue` |

The input field takes the entire resource string. Keep public demos for these five providers simulated.

## Custom servers

Start with an administrator-approved HTTPS endpoint without query parameters, credentials or a fragment. Changing it disables the connection, removes all its credentials and clears approvals. Discovery exposes only candidate read names. Require state `new`, `changed` or `approved` and review the tool, its single required string argument and its actual behavior before saving. Review again after a fingerprint change.

Each entry in `operations` for Custom also requires a `policy`. For example, use the returned fingerprint in this approval.

```json
{
  "id": "custom.read_item",
  "fingerprint": "<from discovery>",
  "policy": { "argument": "id", "values": ["item-42"], "fields": ["status"] }
}
```

Use the `argument` from discovery, 1–50 permitted resource identifiers and 1–12 output field names. Only matching identifiers go out. Only bounded scalar values from the selected fields come back. No returned links are promoted to sources. A read-only hint alone grants no access.

## Operations and rollback

Keep `integrations.mcp.enabled` off until the destination, allowed roles and data disclosure have been reviewed. Provision each credential in the Admin UI. Provider accounts need no environment variables. Use a separate server-side HexDB identity for the website. Configure its connection IDs in one server-owned map. A public browser supplies only a scenario ID.

The Oracle may hold replicated sealed grants. The normal runtime permits only partition zero’s writable Overseer to open them, obtain tokens or contact a provider. This control relies on the server enforcing its role. Lattice members share the existing key infrastructure. Keep all members inside the same trust boundary.

Rotate a grant by repeating the credential PUT. Replacing the registered OAuth client removes all personal grants on that connection. DELETE the credential with `?shared=true` for an administrator-managed credential, or omit the parameter for a personal grant. Retire the old credential at the vendor too. Disable a connection with a revision-checked PATCH, or turn off the lattice switch to block all reads. After restoration verify the destination and roles, reauthorize, test and explicitly re-enable. Inbound MCP and native integrations are independent.

## Verification on December 28, 2026

| Provider | Runtime check | Live check | Public mode |
| --- | --- | --- | --- |
| Microsoft Learn | Fixed question, filtering, links and cap | Passed anonymously. Protocol `2026-07-28` returned three official links for `Azure retry guidance`. | Simulated until operator activation |
| GitHub | Mock PAT, repository and tool constraints, Tess with and without an Oracle | Pending manual PAT entry, discovery and one latest-release read | Simulated |
| Atlassian | Mock client credentials, snapshot, status and exact ordered steps | Pending manual service credentials, scope and cost review, discovery and the two mapped reads | Simulated |
| Stripe | Sandbox status contract | Pending independent sandbox check | Simulated |
| Notion | Authorized page contract | Pending independent sign-in and read | Simulated |
| Sentry | Project-scoped summary contract | Pending independent sign-in and read | Simulated |
| Supabase | Development project metadata contract | Pending independent sign-in and read | Simulated |
| Linear | Issue status contract and mock delegated sign-in | Pending independent sign-in and read | Simulated |

Custom has offline policy and endpoint-change coverage and no public scenario. The other 12 Confluence documentation pages, including `65958` and `295123`, are outside the public allowlist. No seeding is necessary.

Run the anonymous Learn check separately with `cargo test --locked --workspace --test mcp_connections anonymous_learn_smoke -- --ignored --exact --nocapture`. It creates a temporary lattice and does not change a deployment. For the two pending authenticated demos record the negotiated version, operation, retrieval time and sanitized outcome in the deployment checklist. Leave them simulated until both the runtime and website checks pass.

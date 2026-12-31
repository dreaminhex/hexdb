# Atlassian

A connection covers one Atlassian Cloud site. Start with a single issue or
page if you only need one item. A board or space covers many items.

## Choose how to sign in

For shared access, have an organization admin create an
[Atlassian service account](https://support.atlassian.com/atlassian-ai-gateway/docs/authenticate-with-a-service-account/)
with access to the test project or space. Create OAuth 2.0 client credentials
for Rovo MCP. Include `read:me` and `read:account` and the appropriate product
read scopes (`read:jira:agent-interface` or `read:confluence:agent-interface`).
Review the tools that account can use before sharing the connection.

Choose **Atlassian**, enter the site such as `example.atlassian.net`, then
the **Client ID** and **Client secret**. HexDB handles token renewal. For
individual accounts, use [OAuth sign-in](../README.md#oauth-sign-in).
A bearer token is also supported. The endpoint is `https://mcp.atlassian.com/v2/mcp`.

## Choose the smallest read

Paste a board or space home link in its matching field, or expand
**Individual issues or pages**. HexDB looks up the site's cloud ID.
Keep links from other sites on separate connections.

| Enter in the UI | Approved operation | Check in Explore |
|---|---|---|
| Board number `2` | `jira.board` | Up to 50 open issues on the board and backlog, including work assigned to others |
| Issue key `OPS-12` | `jira.issue` | That issue's key, summary and status |
| Space key `TEAM` | `confluence.space` | Up to 50 published page titles and IDs |
| Page ID `123456` | `confluence.page` | That published page, which can include its text |

[Connect and approve](../README.md#check-the-connection) only the reads
you chose. To open pages from an approved space, review and approve the
page read too. When changing access, choose **Save and review reads**,
then **Save approved reads**. Confirm the page or issue still belongs to
the intended site. If a tool is missing, compare the account's product
permissions and scopes with the requested read.

## Direct read

With only `OPS-12` approved, use its issue key in the request. For an API
connection the resource list includes `site:example.atlassian.net` and
`jira:OPS-12`. The input below uses the unprefixed key.

```json
{"operation":"jira.issue","input":{"issue":"OPS-12"}}
```

For a board, space or page use the corresponding operation with the single
string field `board`, `space` or `page`. Remove the test connection and revoke
only the service credential or authorization created for it.

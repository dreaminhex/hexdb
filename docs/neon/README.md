# Neon

Check which PostgreSQL version a project runs. You need one Neon project and
an API key. HexDB talks directly to [Neon's MCP server](https://neon.com/docs/ai/neon-mcp-server).
You can skip the Neon CLI, editor plugins and database connection strings.

## Prepare a project

1. Open the project in the [Neon Console](https://console.neon.tech/).
   Under [project settings](https://neon.com/docs/manage/projects) → **General**,
   copy the project ID, for example `quiet-river-12345678`. Record the name,
   region and PostgreSQL major version for comparison.
2. In the owning organization's **Settings → API keys**, an organization
   administrator can select **Create new → Project-scoped** and choose
   that one project. Give the test key a recognizable name.

**The key can write.** A [project-scoped key](https://neon.com/docs/manage/api-keys)
has Editor access to resources inside the chosen project. Personal and
organization keys can reach multiple projects. Use a disposable project
and keep the key private even though this HexDB read only fetches metadata.

## Connect and verify

Choose **Neon**, paste the secret into **Neon API key** and enter just
the ID under **Project ID**. Each project needs its own connection.
HexDB adds `readonly=true`, the selected `projectId` and `category=projects`
to `https://mcp.neon.tech/mcp`.

[Connect and approve](../README.md#check-the-connection) `neon.project`
(tool `describe_project`). In **Explore → Project details**, verify the ID,
name, region and PostgreSQL version against the project. If the key works
elsewhere but the read fails, check that the ID belongs to that key's project.

```json
{"operation":"neon.project","input":{"project":"quiet-river-12345678"}}
```

Delete the test connection in HexDB. Return to the organization's **API keys**
page and revoke the key created for this test. Keep any existing project intact.

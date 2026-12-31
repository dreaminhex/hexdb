# Tess integration guides

HexDB 3.3.7 includes 16 built-in sources. Pick a guide, prepare one test
resource, then [check the connection](#check-the-connection). For a first
look without an account, try AWS Knowledge or Microsoft Learn.

## Public documentation

| Guide | Sign-in | Try in Explore |
|---|---|---|
| [AWS Knowledge](aws/README.md) | None | Search for `S3 lifecycle rules` |
| [Microsoft Learn](microsoft-learn/README.md) | None | Search for `Azure Storage retry policy` |

## Databases and streaming

| Guide | Credential | What to compare with the provider |
|---|---|---|
| [Azure Cosmos DB](azure-cosmos/README.md) | Microsoft Entra access token | Container names in one database |
| [Confluent Cloud](confluent-cloud/README.md) | Cloud API key and secret | Kafka cluster phase, cloud and region |
| [Databricks](databricks/README.md) | Workspace access token | Column names from a Unity Catalog function |
| [Google BigQuery](google-bigquery/README.md) | Google Cloud access token | Top-level column names |
| [MongoDB Atlas](mongodb-atlas/README.md) | Managed MCP client ID and secret | Cluster state, pause flag and MongoDB version |
| [Neon](neon/README.md) | Project API key | Project name, region and PostgreSQL version |
| [Snowflake](snowflake/README.md) | Programmatic access token | Column names from a SQL function |
| [Supabase](supabase/README.md) | OAuth | Public table and column names in a development project |

## Work, code and billing

| Guide | Credential | What to compare with the provider |
|---|---|---|
| [Atlassian](atlassian/README.md) | Service account, OAuth or bearer token | Jira boards and issues, Confluence spaces and pages |
| [GitHub](github/README.md) | Personal access token or OAuth | Latest published HexDB release |
| [Linear](linear/README.md) | OAuth | Issue identifier and status |
| [Notion](notion/README.md) | OAuth | Page title and text |
| [Sentry](sentry/README.md) | OAuth | Issue status, title and event count |
| [Stripe](stripe/README.md) | OAuth | Sandbox invoice status, amount due and currency |

## Check the connection

1. As a HexDB administrator, open **Integrations → Tess sources → Add source**.
   Choose the built-in provider and give the connection a name. Use the
   guide's resource format, substituting your own identifiers. Only Azure
   Cosmos DB, Databricks and Snowflake need an **MCP endpoint**.
2. Leave other roles unchecked for the first test. Enter credentials only
   in their designated fields. The setup form saves a shared credential
   unless you use [OAuth](#oauth-sign-in). A credential may have more
   access at the provider than the read you approve in HexDB.
3. Select **Connect**. This enables external MCP connections if needed.
   Complete sign-in if prompted. Testing and discovery inspect the server
   without running a tool. Review the exact read in the guide, then select
   **Allow and turn on**. Leave a missing or incompatible read disabled.
4. Choose **Explore** on the source card. This contacts the provider with
   the selected identifier or public search terms. It needs `ai.chat.enabled`
   and `chat` permission, and works without an AI model. Compare the result
   with the provider before adding roles under **Manage access**.
5. For a second check, send the guide's JSON body to
   `POST /integrations/mcp/connections/{id}/read` using a signed-in HexDB
   account with `integrations` permission and access to the connection.
   Replace `{id}` with the connection ID. Compare `content` with Explore.
   For a scoped read, try a different, unapproved identifier of the same
   format. Expect `mcp_argument_refused`.

If access fails, check the account, credential expiry and resource spelling
before granting anything else. A changed tool needs review and approval
again. To retire a test, disable and delete the test connection in HexDB,
then revoke any dedicated credential or grant at the provider. Deleting
the connection removes its stored credentials from HexDB.

## OAuth sign-in

Set `email.link_url` to the public HTTPS address of the lattice and open
the admin UI there. Register the exact callback shown in **Add source**
with the provider. Enter the registered client ID and, if issued, the
client secret. HexDB expects an existing OAuth client. If your provider
cannot register this callback, stop before sharing the source.

Each user chooses **Sign in** and authorizes their own account. A pending
sign-in expires after ten minutes. Restart it after a failover. Replacing
the application signs everyone out. After a test, revoke the test user's
app authorization at the provider if it is no longer needed.

## Snowflake and Databricks functions

Review the function body, its owner's access and the execution grants before
approving it. HexDB supplies one `table_id` and never sends SQL. Use the
exact spelling in the metadata view. Each of the three name components
accepts 1 to 96 ASCII letters, digits, underscores or hyphens.

Confirm that the allowed name returns a JSON object or its JSON text, such
as `{"table_id":"main.sales.orders","columns":["order_id","customer_id","total"]}`.
An unapproved name must return no metadata. Repeat both checks after changes
to the function or grants. HexDB keeps at most 100 column or container names
and sets `truncated` when it leaves any out.

See the [manual](../MANUAL.md#external-mcp-servers) for the full API,
permissions, error codes and custom servers. The [3.3.7 release notes](../packaging/release-notes/v3.3.7.md)
distinguish live checks from simulations.

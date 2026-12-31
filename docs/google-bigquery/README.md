# Google BigQuery

Compare the top-level column names in one table. The test works with zero
rows and requires no SQL or metadata function.

## Prepare the table and access

1. In the [BigQuery console](https://console.cloud.google.com/bigquery)
   choose a test project and enable the BigQuery API. Pick a table or
   create an empty table named `orders` in a test dataset named `sales`.
   For the example, add `order_id` and `customer_id` as integers, then
   `total` as a numeric field. Record the order shown under **Schema**.
2. Use the **project ID**, dataset ID and table ID. For example, project
   `demo-project` gives `demo-project.sales.orders`. Leave out SQL quoting,
   URLs, wildcards and the display name of the project.
3. Use a dedicated identity. Check
   [MCP tool access](https://docs.cloud.google.com/bigquery/docs/use-bigquery-mcp)
   (`mcp.tools.call`) and permission to
   [read table metadata](https://docs.cloud.google.com/bigquery/docs/reference/rest/v2/tables/get)
   (`bigquery.tables.get`) on the intended table. This lookup uses
   [get_table_info](https://docs.cloud.google.com/bigquery/docs/reference/mcp/tools_list/get_table_info).
   It doesn't submit a query job or fetch rows.
4. Obtain a short-lived Google OAuth access token for
   `https://www.googleapis.com/auth/bigquery` using your approved Google
   sign-in. That scope can permit writes across accessible projects.
   Limit the identity's IAM grants before issuing the token.

## Connect and verify

Choose **Google BigQuery**. The endpoint is `https://bigquery.googleapis.com/mcp`.
Use **Google Cloud access token** for the token and **Tables** for the
three-part ID. [Connect and approve](../README.md#check-the-connection)
`bigquery.table` (tool `get_table_info`).

In **Explore → Table columns**, the example should show `order_id`,
`customer_id` and `total` in order. HexDB returns up to 100 top-level
names. Nested field definitions and sample values are omitted.

```json
{"operation":"bigquery.table","input":{"table":"demo-project.sales.orders"}}
```

If the token expires, replace it through the source menu. After testing,
delete the connection, revoke the test sign-in and remove any temporary
IAM grants. Keep the dataset if other work depends on it.

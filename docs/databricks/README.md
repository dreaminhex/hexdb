# Databricks setup for Tess

**Live verification is pending.** Before creating a token or running the
setup SQL, have a workspace administrator open the username menu in the
top bar and check [Previews](https://docs.databricks.com/aws/en/admin/workspace-settings/manage-previews)
for **Managed MCP Servers**. The functions endpoint requires this workspace
preview. The **Personal Access Tokens** switch controls a separate feature.
If the preview is unavailable, stop here.

In the SQL editor, run
`SHOW CATALOGS;` to check whether you have access to `main`. The preset
expects its function there. If either prerequisite is missing, stop before
creating any objects or credentials. See
[Databricks-provided MCPs](https://docs.databricks.com/aws/en/agents/mcp-tools/built-in-mcp-services),
[SQL functions](https://docs.databricks.com/aws/en/sql/language-manual/sql-ref-syntax-ddl-create-sql-function)
and [Unity Catalog columns](https://docs.databricks.com/aws/en/sql/language-manual/information-schema/columns).

In an isolated test catalog with no existing `sales` or `hexdb` schemas,
run these statements one at a time. Stop if a name is already in use.
The table can stay empty.

```sql
CREATE SCHEMA main.sales;
CREATE SCHEMA main.hexdb;
CREATE TABLE main.sales.orders (
  order_id BIGINT, customer_id BIGINT, total DECIMAL(12, 2)
) USING DELTA;
```

Create the function and run both checks in the SQL editor.

```sql
CREATE FUNCTION main.hexdb.table_schema(table_id STRING)
RETURNS STRING
LANGUAGE SQL
READS SQL DATA
COMMENT 'Return column names for a permitted table'
RETURN
  SELECT to_json(named_struct(
    'table_id', concat_ws('.', table_catalog, table_schema, table_name),
    'columns', transform(
      array_sort(collect_list(named_struct('pos', ordinal_position, 'col', column_name))),
      c -> c.col
    )
  ))
  FROM main.information_schema.columns
  WHERE table_schema = 'sales'
    AND table_name IN ('orders')
    AND concat_ws('.', table_catalog, table_schema, table_name) = table_id
  GROUP BY table_catalog, table_schema, table_name;

SELECT main.hexdb.table_schema('main.sales.orders');
SELECT main.hexdb.table_schema('main.sales.other');
```

Use `https://<workspace-host>/api/2.0/mcp/functions/main/hexdb/table_schema`
with your workspace on `cloud.databricks.com`, `azuredatabricks.net` or
`gcp.databricks.com`. The tool is `main__hexdb__table_schema`. Approve
`databricks.table` for `main.sales.orders` using a short-lived workspace
access token.

In **Databricks**, enter the URL in **MCP endpoint**, the token in
**Workspace access token** and `main.sales.orders` under **Tables**.
Check that the connection identity has access to the catalog and schema
and permission to execute the reviewed function. In
[Explore](../README.md#check-the-connection), compare **Unity Catalog columns**
with `order_id`, `customer_id` and `total` in that order. The direct read
should agree.

```json
{"operation":"databricks.table","input":{"table":"main.sales.orders"}}
```

Delete the test connection and revoke its token. Remove only the function,
table and empty schemas you created exclusively for this test. Keep the
existing catalog in place.

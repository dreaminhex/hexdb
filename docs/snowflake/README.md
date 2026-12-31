# Snowflake setup for Tess

**Stop after statement 4 of the test script.** Check both results before
creating the MCP server or issuing credentials.

In Snowsight, open [Projects → Workspaces](https://docs.snowflake.com/en/user-guide/ui-snowsight/workspaces-working)
and choose **+ Add New → SQL File**. Select the test role and run each
statement separately.

```sql
SHOW MCP SERVERS LIKE 'HEXDB' IN ACCOUNT;
SHOW WAREHOUSES;
```

An empty [server list](https://docs.snowflake.com/en/sql-reference/sql/show-mcp-servers)
is normal on a fresh account. It does not confirm permission to create a
server. If either command fails, check the error before continuing. Choose a
[warehouse](https://docs.snowflake.com/en/sql-reference/sql/show-warehouses)
with a positive `auto_suspend` value and use its name in place of `COMPUTE_WH`
below. Wait until the server is ready before creating a token.

The configuration uses a single SQL function. See Snowflake's
[managed MCP functions](https://docs.snowflake.com/en/user-guide/snowflake-cortex/cortex-agents-mcp)
and [COLUMNS view](https://docs.snowflake.com/en/sql-reference/info-schema/columns).

Copy [the Snowflake test script](snowflake-test.sql) into the SQL file.
Use a setup role such as `SYSADMIN` that can create a database and use the
warehouse. The test query may resume the warehouse and consume credits.
Run each numbered statement separately. Stop on any error.

1. Create `HEXDB_TEST_337`. If the name is taken, choose a fresh name
   throughout the script and connection settings before starting again.
2. Create the empty `PUBLIC.ORDERS` table.
3. Create the function. Keep the tool name and input field as shown.
4. Confirm that `ORDERS_METADATA` contains `HEXDB_TEST_337.PUBLIC.ORDERS`
   and the columns `ORDER_ID`, `CUSTOMER_ID`, `TOTAL` in order. The function
   must return nothing for the metadata view, so `OTHER_BLOCKED` must be true.

If you missed the result, open [Query History](https://docs.snowflake.com/en/user-guide/ui-snowsight/workspaces-working)
and select the query containing `OTHER_BLOCKED`. Alternatively, run just the
final `SELECT` from the test script again.

After both checks pass, run [the server creation script](snowflake-mcp-server.sql)
once in a separate SQL file. Skip this step if you already created the
server for this test. The script defines a single tool and issues no grants.

For an isolated test account, run [the test role script](snowflake-test-role.sql)
once with a role that can create roles and manage grants. It creates
`HEXDB_TEST_337_READER` and assigns it to the signed-in user. It grants
[usage of the server and function](https://docs.snowflake.com/en/user-guide/snowflake-cortex/cortex-agents-mcp)
and their database, schema and warehouse. Warehouse use can consume credits.
It also grants [`REFERENCES`](https://docs.snowflake.com/en/user-guide/security-access-control-privileges)
on the test table alone. This permits viewing its structure and referencing
its keys in foreign key constraints. The script grants no row reads or writes.
Check any privileges inherited through `PUBLIC` separately.

Stop and check the result. The script reports whether it found a network
policy on the user or account. It does not verify that the policy allows
the client address. If the script fails, inspect the error before retrying.
Snowflake can retain a role or grants created before the error.

Before creating credentials, open a new SQL tab and run
[the reader check](snowflake-check-reader.sql) in full. Secondary roles are
off for this session. Verify that `TEST_ROLE` is `HEXDB_TEST_337_READER`,
the function returns the same three columns and `OTHER_BLOCKED` is true.
`VISIBLE_COLUMNS` counts the columns the role can see directly in
[`INFORMATION_SCHEMA.COLUMNS`](https://docs.snowflake.com/en/sql-reference/info-schema/columns).
Expect `VISIBLE_COLUMNS` to be 3. Keep the administrative session separate.
The service user can still have different access from the person running
the SQL check. Verify the preview with the actual connection credential.

If discovery succeeds but the Snowflake function returns empty text, HexDB
reports `mcp_invalid_response`. In the live test, the service user needed
the table grant even though the interactive SQL check had passed. For a
test role created with an earlier script, apply the missing grant once
from the administrative session.

```sql
GRANT REFERENCES ON TABLE HEXDB_TEST_337.PUBLIC.ORDERS TO ROLE HEXDB_TEST_337_READER;
```

If the result is `NO NETWORK POLICY FOUND` in a fresh test account, run
[the test client script](snowflake-test-client.sql) once from the same
network as HexDB. **Stop at the status message.** It creates a passwordless
service user, `HEXDB_TEST_337_CLIENT`, assigns the test role and applies a
[network policy](https://docs.snowflake.com/en/user-guide/network-policies)
only to that new user. The rule allows just the [IPv4 address Snowflake
observes](https://docs.snowflake.com/en/sql-reference/functions/current_ip_address)
for your session. A VPN or proxy can give the browser and HexDB different
addresses. If they differ, check the network before proceeding.

The script returns `TEST CLIENT READY` on success and creates no token.
Login expires after one day. The objects remain until removed. Keep the
result private when you run [the token statement](snowflake-test-token.sql)
for this service user. Copy only `token_secret` into the credential field.
Snowflake displays it once. Never include it in a screenshot or bug report.

Use the endpoint
`https://<org>-<account>.snowflakecomputing.com/api/v2/databases/HEXDB_TEST_337/schemas/PUBLIC/mcp-servers/HEXDB`.
In **Snowflake**, enter `HEXDB_TEST_337.PUBLIC.ORDERS` under **Tables**.
Use a short-lived
[programmatic access token](https://docs.snowflake.com/en/user-guide/programmatic-access-tokens)
restricted to `HEXDB_TEST_337_READER`. Verify the network policy allows
the client before issuing the token. Keep network policy requirements in place.
The annotations describe the tool to a client. The role's grants and the
function body determine what it can actually read.

Approve `snowflake.table` (tool `hexdb_table_schema`). In
[Explore](../README.md#check-the-connection), compare **Table columns** with
the three names from statement 4. The direct read should return the same names.

```json
{"operation":"snowflake.table","input":{"table":"HEXDB_TEST_337.PUBLIC.ORDERS"}}
```

## Retire the Snowflake test

Disable the connection and remove its credential from HexDB. In the original
administrator session, [revoke the token](https://docs.snowflake.com/en/sql-reference/sql/alter-user-remove-programmatic-access-token)
for the test service user.

```sql
ALTER USER HEXDB_TEST_337_CLIENT REMOVE PROGRAMMATIC ACCESS TOKEN IF EXISTS HEXDB_337_CHECK;
```

**Optional deletion.** If you created all seven objects in this walkthrough
and kept them exclusively for testing, review [the cleanup script](snowflake-test-cleanup.sql).
It checks that Snowflake reports an empty test table, then deletes the
service user before its [network policy](https://docs.snowflake.com/en/sql-reference/sql/drop-network-policy)
and rule. It also drops the role, MCP server, function and test table.
It leaves the database and warehouse in place. If setup was incomplete or
any objects have been reused, skip the script and review them individually.

-- Run once, only after verifying statement 4 in snowflake-test.sql.
-- Expect HEXDB_TEST_337.PUBLIC.ORDERS with ORDER_ID, CUSTOMER_ID, TOTAL
-- in that order and OTHER_BLOCKED = TRUE. Skip if the server already exists.
-- This creates one MCP tool. It creates no credentials or role grants.
CREATE MCP SERVER HEXDB_TEST_337.PUBLIC.HEXDB
FROM SPECIFICATION $$
  tools:
    - name: "hexdb_table_schema"
      title: "Table column names"
      type: "GENERIC"
      identifier: "HEXDB_TEST_337.PUBLIC.HEXDB_TABLE_SCHEMA"
      description: "List column names for the HexDB test orders table."
      annotations:
        readOnlyHint: true
        destructiveHint: false
        idempotentHint: true
        openWorldHint: false
      config:
        type: "function"
        warehouse: "COMPUTE_WH"
        input_schema:
          type: "object"
          properties:
            table_id:
              type: "string"
              description: "Fully qualified table name"
          required: ["table_id"]
$$;

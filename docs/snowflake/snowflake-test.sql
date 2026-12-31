-- STOP after statement 4 and check both results before creating the MCP server.
-- HexDB 3.3.7 | Snowflake test in an isolated database
-- Select SYSADMIN and COMPUTE_WH in Snowsight. Run one statement at a time.
-- Stop on any error. Running the checks can use warehouse credits.

-- 1. If this name already exists, stop here. Do not reuse the database.
CREATE DATABASE HEXDB_TEST_337;

-- 2. Leave the table empty.
CREATE TABLE HEXDB_TEST_337.PUBLIC.ORDERS (
  ORDER_ID NUMBER,
  CUSTOMER_ID NUMBER,
  TOTAL NUMBER(12, 2)
);

-- 3. The argument is compared as text. Only this table's metadata can match.
CREATE FUNCTION HEXDB_TEST_337.PUBLIC.HEXDB_TABLE_SCHEMA(table_id VARCHAR)
RETURNS VARCHAR
LANGUAGE SQL
AS
$$
  SELECT TO_JSON(OBJECT_CONSTRUCT(
    'table_id', table_catalog || '.' || table_schema || '.' || table_name,
    'columns', ARRAY_AGG(column_name) WITHIN GROUP (ORDER BY ordinal_position)
  ))
  FROM HEXDB_TEST_337.INFORMATION_SCHEMA.COLUMNS
  WHERE table_catalog = 'HEXDB_TEST_337'
    AND table_schema = 'PUBLIC'
    AND table_name = 'ORDERS'
    AND table_catalog || '.' || table_schema || '.' || table_name = table_id
  GROUP BY table_catalog, table_schema, table_name
$$;

-- 4. Expect ORDER_ID, CUSTOMER_ID, TOTAL in order and OTHER_BLOCKED = TRUE.
-- The second request names an existing view outside the permitted table.
SELECT
  HEXDB_TEST_337.PUBLIC.HEXDB_TABLE_SCHEMA(
    'HEXDB_TEST_337.PUBLIC.ORDERS'
  ) AS ORDERS_METADATA,
  HEXDB_TEST_337.PUBLIC.HEXDB_TABLE_SCHEMA(
    'HEXDB_TEST_337.INFORMATION_SCHEMA.COLUMNS'
  ) IS NULL AS OTHER_BLOCKED;

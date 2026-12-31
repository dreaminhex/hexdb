-- Run this file once after creating the test MCP server, then stop.
-- Use a role that can create roles and manage grants in this test account.
-- No token is created. The network policy checks do not change any settings.
-- If a statement fails, earlier grants can remain. Check the error before retrying.

EXECUTE IMMEDIATE $$
DECLARE
  test_user VARCHAR DEFAULT '"' || REPLACE(CURRENT_USER(), '"', '""') || '"';
  account_check VARCHAR;
  user_check VARCHAR;
  policy_count INTEGER;
BEGIN
  -- Check both scopes before creating anything. Report only presence or absence.
  SHOW PARAMETERS LIKE 'NETWORK_POLICY' IN ACCOUNT;
  account_check := SQLID;
  SHOW PARAMETERS LIKE 'NETWORK_POLICY' IN USER;
  user_check := SQLID;
  SELECT COUNT(*) INTO :policy_count
  FROM (
    SELECT "key", "value" FROM TABLE(RESULT_SCAN(:account_check))
    UNION ALL
    SELECT "key", "value" FROM TABLE(RESULT_SCAN(:user_check))
  ) AS settings
  WHERE "key" = 'NETWORK_POLICY' AND NULLIF(TRIM("value"), '') IS NOT NULL;

  -- A name collision stops the block before any existing role can receive grants.
  CREATE ROLE HEXDB_TEST_337_READER;
  GRANT USAGE ON DATABASE HEXDB_TEST_337 TO ROLE HEXDB_TEST_337_READER;
  GRANT USAGE ON SCHEMA HEXDB_TEST_337.PUBLIC TO ROLE HEXDB_TEST_337_READER;
  -- Make the columns visible to the service user without granting SELECT.
  GRANT REFERENCES ON TABLE HEXDB_TEST_337.PUBLIC.ORDERS TO ROLE HEXDB_TEST_337_READER;
  GRANT USAGE ON FUNCTION HEXDB_TEST_337.PUBLIC.HEXDB_TABLE_SCHEMA(VARCHAR)
    TO ROLE HEXDB_TEST_337_READER;
  GRANT USAGE ON MCP SERVER HEXDB_TEST_337.PUBLIC.HEXDB TO ROLE HEXDB_TEST_337_READER;
  GRANT USAGE ON WAREHOUSE COMPUTE_WH TO ROLE HEXDB_TEST_337_READER;
  GRANT ROLE HEXDB_TEST_337_READER TO USER IDENTIFIER(:test_user);

  IF (policy_count > 0) THEN
    RETURN 'ROLE CREATED | NETWORK POLICY FOUND';
  END IF;
  RETURN 'ROLE CREATED | NO NETWORK POLICY FOUND';
END;
$$;

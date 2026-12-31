-- OPTIONAL DELETION. Stop if you want to keep the setup or reused any objects.
-- Run only after revoking HEXDB_337_CHECK, in the isolated test account.
-- This removes the test service user, its network policy and rule, the reader
-- role, the MCP server, the function and the empty ORDERS test table.
-- It leaves the database, warehouse and personal login in place.
-- DDL commits separately. On error, inspect the remaining objects before retrying.

EXECUTE IMMEDIATE $$
DECLARE
  empty_test_tables INTEGER;
BEGIN
  SELECT COUNT(*) INTO :empty_test_tables
  FROM HEXDB_TEST_337.INFORMATION_SCHEMA.TABLES
  WHERE TABLE_SCHEMA = 'PUBLIC' AND TABLE_NAME = 'ORDERS'
    AND TABLE_TYPE = 'BASE TABLE' AND ROW_COUNT = 0;
  IF (empty_test_tables <> 1) THEN
    RETURN 'STOP | EXPECTED ONE EMPTY ORDERS TEST TABLE';
  END IF;

  DROP USER HEXDB_TEST_337_CLIENT;
  DROP NETWORK POLICY HEXDB_TEST_337_POLICY;
  DROP NETWORK RULE HEXDB_TEST_337.PUBLIC.HEXDB_CLIENT_IP;
  DROP ROLE HEXDB_TEST_337_READER;
  DROP MCP SERVER HEXDB_TEST_337.PUBLIC.HEXDB;
  DROP FUNCTION HEXDB_TEST_337.PUBLIC.HEXDB_TABLE_SCHEMA(VARCHAR);
  DROP TABLE HEXDB_TEST_337.PUBLIC.ORDERS RESTRICT;

  RETURN 'TEST OBJECTS REMOVED | DATABASE RETAINED';
END;
$$;

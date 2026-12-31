-- Run this file once, then stop. It creates no token.
-- For the isolated test account with NO NETWORK POLICY FOUND only.
-- Use the same network as the local HexDB process. Do not share the IP address.
-- The new policy applies only to the new service user. Login expires in one day.
-- On error, stop and check what was created before retrying.

EXECUTE IMMEDIATE $$
DECLARE
  client_ip VARCHAR DEFAULT CURRENT_IP_ADDRESS();
  policy_check VARCHAR;
  unset_count INTEGER;
  rule_sql VARCHAR;
BEGIN
  -- Never override an account policy with a user policy.
  SHOW PARAMETERS LIKE 'NETWORK_POLICY' IN ACCOUNT;
  policy_check := SQLID;
  SELECT COUNT(*) INTO :unset_count
  FROM TABLE(RESULT_SCAN(:policy_check))
  WHERE "key" = 'NETWORK_POLICY' AND NULLIF(TRIM("value"), '') IS NULL;
  IF (unset_count <> 1) THEN
    RETURN 'STOP | CHECK ACCOUNT POLICY';
  END IF;

  IF (client_ip IS NULL OR client_ip = '0.0.0.0' OR
      NOT REGEXP_LIKE(client_ip, '^[0-9]{1,3}([.][0-9]{1,3}){3}$')) THEN
    RETURN 'STOP | NO CLIENT IPV4';
  END IF;

  -- The only variable in the DDL is the validated IPv4 address from Snowflake.
  rule_sql := 'CREATE NETWORK RULE HEXDB_TEST_337.PUBLIC.HEXDB_CLIENT_IP '
           || 'TYPE = IPV4 VALUE_LIST = (''' || client_ip || '/32'') MODE = INGRESS';
  EXECUTE IMMEDIATE rule_sql;
  CREATE NETWORK POLICY HEXDB_TEST_337_POLICY
    ALLOWED_NETWORK_RULE_LIST = ('HEXDB_TEST_337.PUBLIC.HEXDB_CLIENT_IP');

  -- Plain CREATE stops on a name collision. Never modify an existing user.
  CREATE USER HEXDB_TEST_337_CLIENT
    TYPE = SERVICE
    DAYS_TO_EXPIRY = 1
    DEFAULT_ROLE = HEXDB_TEST_337_READER
    DEFAULT_SECONDARY_ROLES = ()
    DEFAULT_WAREHOUSE = COMPUTE_WH
    NETWORK_POLICY = HEXDB_TEST_337_POLICY;
  GRANT ROLE HEXDB_TEST_337_READER TO USER HEXDB_TEST_337_CLIENT;
  RETURN 'TEST CLIENT READY';
END;
$$;

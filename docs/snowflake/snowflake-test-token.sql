-- Keep the result private. Never paste it into chat, a file or a screenshot.
-- Run once in the test account when the local credential field is ready.
-- Copy just token_secret to that field, then stop. It is shown only once.
ALTER USER HEXDB_TEST_337_CLIENT ADD PROGRAMMATIC ACCESS TOKEN HEXDB_337_CHECK
  ROLE_RESTRICTION = 'HEXDB_TEST_337_READER'
  DAYS_TO_EXPIRY = 1;

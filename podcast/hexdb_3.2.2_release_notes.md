# HexDB 3.2.2 | Integration connections and grants

Source notes for the HexDB Podcast

## One account and channel should not become every account and channel

HexDB 3.2 introduces the configuration contract for integration providers without pretending that delivery is already implemented.

An integration connection represents one provider account, one owner, one integration principal and one credential reference. Separate Slack channels and HubSpot accounts therefore remain separate installations, with separate credentials, destination grants, configuration revisions and checkpoint namespaces.

Notification rules describe a committed event, source tessellations, filters, approved fields and an allowed destination. Import jobs describe a HubSpot source, approved fields, destination tessellation and schedule. The adapter contract uses stable event, connection and rule revisions for both providers.

## Permissions stay current

Integration configuration is separate from ordinary document access. Administrators approve principals and grants. An integration operator can manage ordinary operations, but changing the connection's principal, account, destinations or credential requires administrator approval.

Before a notification or import is prepared, HexDB evaluates the integration principal against the current tessellation permissions:

- the source row must be allowed;
- hidden fields stay hidden;
- masked fields stay masked;
- the filter cannot probe hidden or masked fields;
- the destination must remain granted; and
- import writes require write access to the destination.

Changing or revoking a grant affects later preparation and replay. A paused or revoked connection cannot use a stale credential.

## Secrets stay write-only

Credentials are sealed before storage and are accepted only on configuration writes. Connection reads, exports, audit records and errors show a credential fingerprint but never the credential or webhook URL.

Each connection has a distinct checkpoint namespace, so secrets and recovery state do not bleed across installations. Malformed stored configuration is rejected without echoing the invalid value.

## What was checked

The integration unit and end-to-end tests cover:

- isolated connections and distinct credential references;
- credential rotation on one connection;
- pausing one connection without changing another;
- malformed and redacted configuration;
- restart and credential recovery;
- denied rows and tessellations;
- masked and hidden fields;
- revoked destinations and integration grants; and
- legacy alert and plugin configuration round-trips.

The configuration API remains behind the in-development integrations work. It does not add provider delivery, an outbox worker or an admin integrations page yet.

## Verifying the change

- `cargo test --locked -p hexdb_tests --test integrations`
- `cargo test --locked -p hexdb_core integrations::tests`
- `cargo clippy --locked -p hexdb_core -p hexdb_api -p hexdb_tests --all-targets -- -D warnings`

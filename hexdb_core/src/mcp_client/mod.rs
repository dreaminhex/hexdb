// HexDB Core MCP client: reading from other companies' MCP servers
//
// Tess can look things up in an external service (Jira, GitHub, Microsoft Learn)
// through its MCP server. This module is the outbound side only; HexDB's own MCP
// server (`POST /mcp`) is separate and never offers a remote tool. The design is in
// design/external-mcp.md.
//
// `transport` talks to one server: it finds out which protocol revision the server
// speaks, lists its tools and calls one, once. It knows nothing about users, roles or
// which tools are approved.
//
// `store` keeps the connections administrators set up and their credentials, sealed,
// and is the only place one is opened. `token` gets a service account's access tokens.
// `operations` says what may be read from each provider, with which arguments, and what
// is kept of the answer. `read` checks a user's request against all of it and makes it.

mod atlassian;
mod cloud;
pub mod custom;
pub(crate) mod outbound;
pub mod oauth;
pub mod operations;
mod presets;
pub mod read;
pub mod store;
mod token;
pub mod transport;

pub use transport::{Connection, Failure, Limits, Listing, Reply, Target, Tool};

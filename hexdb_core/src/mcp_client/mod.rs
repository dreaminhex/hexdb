// HexDB Core MCP client: reading from other companies' MCP servers
//
// Ask can look things up in an external service (Jira, GitHub, Microsoft Learn)
// through its MCP server. This module is the outbound side only; HexDB's own MCP
// server (`POST /mcp`) is separate and never offers a remote tool. The design is in
// design/external-mcp.md.
//
// `transport` talks to one server: it finds out which protocol revision the server
// speaks, lists its tools and calls one, once. It knows nothing about users, roles or
// which tools are approved.

pub mod transport;

pub use transport::{Connection, Failure, Limits, Listing, Reply, Target, Tool};

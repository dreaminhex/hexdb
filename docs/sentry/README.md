# Sentry

Read a summary of a specific issue. Choose a test issue whose title can
safely be shown to the people using the connection.

1. Copy the organization slug, project slug and short issue identifier
   from Sentry. For example, the issue `WEB-12` in project `web` under
   organization `example` becomes `example/web/WEB-12`.
2. Choose **Sentry**. Under **Issues**, enter one three-part identifier
   per line. All entries must be in the same project. Use a separate
   connection for another project. HexDB scopes the [Sentry MCP server](https://mcp.sentry.dev/)
   to `https://mcp.sentry.dev/mcp/example/web` for this example.
3. Follow [OAuth sign-in](../README.md#oauth-sign-in) with an account
   that can see the issue. [Connect and approve](../README.md#check-the-connection)
   `sentry.issue` (tool `get_issue_details`).
4. In **Explore → Issue summary**, compare the status, title and event count.
   The count can change as events arrive. If the lookup fails, check that
   the organization, project and issue ID all match the selected issue.

## Direct read

```json
{"operation":"sentry.issue","input":{"issue":"example/web/WEB-12"}}
```

This preset has only simulated coverage. Verify the response before
sharing access, then delete the test connection and revoke its OAuth grant.

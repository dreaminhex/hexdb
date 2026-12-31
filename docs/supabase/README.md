# Supabase

**Choose a development project.** HexDB cannot tell from a project URL
whether you use it for production. Start with a small test project that
has a known table in its `public` schema. The table can be empty.

1. Choose **Supabase** and paste the project's dashboard address under
   **Development project Tess may read**. An example is
   `https://supabase.com/dashboard/project/abcdefghijklmnopqrst`. The
   project reference is 20 lowercase letters or digits. Each connection
   supports one reference.
2. Use [OAuth sign-in](../README.md#oauth-sign-in) with access to that
   project. HexDB configures the [Supabase MCP server](https://supabase.com/docs/guides/getting-started/mcp)
   at `https://mcp.supabase.com/mcp` with `project_ref`, `read_only=true`
   and `features=database`. No database password or service role key is needed.
3. [Connect and approve](../README.md#check-the-connection) `supabase.tables`
   (tool `list_tables`). In **Explore → Table names**, compare public table
   and column names with the schema. HexDB keeps up to 20 tables and 40
   columns per table. This operation returns no rows.
4. If the list is empty, check that the selected project contains public
   tables. For a rejected result, check schema names and identifiers.
   Names must use ASCII letters, digits, underscores or hyphens.

## Direct read

```json
{"operation":"supabase.tables","input":{"project":"development:abcdefghijklmnopqrst"}}
```

This preset has only simulated coverage. Verify the table list before
sharing access. Remove the test connection and revoke its OAuth grant.

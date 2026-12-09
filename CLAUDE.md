# Working on HexDB

For a Markdown spec or GitHub implementation issue, use the [implement-spec skill](.claude/skills/implement-spec/SKILL.md). Give it the spec path and stage, or the issue number.

- Start with the named issue or [design note](design/). Read the relevant dated decisions and progress entries. Some notes retain open questions that the maintainer answered further down.
- Put storage, replication, and permission logic in `hexdb_core`. Follow existing entry points in `hexdb_api` (server), `hexdb_query` (GraphQL), `hexdb_cli` (the `hexdb` command), or `hexdb_admin` (React UI). The [repository layout](README.md#repository-layout) covers drivers, plugins, and packaging.
- Preserve the guarantees the change touches. For writes, check what is durable when the caller receives success. For reads, check the caller's permissions, row filters, and field masks through each affected entry point. For storage changes, exercise existing data through upgrade or recovery.
- Use the [CI workflow](.github/workflows/ci.yml) for exact commands and working directories. End-to-end tests in `hexdb_tests/tests/` start real server processes. The [technical manual](MANUAL.md) describes user-visible behavior. Look up the affected section when needed.

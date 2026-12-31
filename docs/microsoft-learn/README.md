# Microsoft Learn

Search [Microsoft Learn](https://learn.microsoft.com/en-us/training/support/mcp)
for public documentation. This source needs no Microsoft account, Azure
subscription or credential. For container names in your own database,
use [Azure Cosmos DB](../azure-cosmos/README.md).

1. In **Integrations → Tess sources → Add source**, choose **Microsoft Learn**.
   The address is fixed at `https://learn.microsoft.com/api/mcp`.
2. [Connect and approve](../README.md#check-the-connection) `learn.search`
   (tool `microsoft_docs_search`). There are no resources to add.
3. In **Explore**, search for `Azure Storage retry policy`. Check a title
   and excerpt against the linked article. HexDB only accepts links on
   `learn.microsoft.com`.

Use public terms. Microsoft receives the search words. In Ask Tess the
words must come from the current question, so repeat the topic in a
follow-up if needed.

## Direct read

```json
{"operation":"learn.search","input":{"query":"Azure Storage retry policy"}}
```

To retire the test, delete its connection in HexDB. No cloud resources
were created.

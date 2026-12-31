# MongoDB Atlas

Check whether a cluster is paused and which MongoDB version it runs.
An existing test cluster is enough. HexDB connects to `https://mcp.mongodb.com/`
without a database user, connection string or local `npx` process.

## Prepare Atlas

1. In [Atlas](https://cloud.mongodb.com/), select the organization and
   project. Copy the 24-character hexadecimal project ID from project
   settings and the exact name of one cluster.
2. A project owner can open **Security → Project Access Manager → Service
   Accounts → Atlas Managed MCP** and choose **Create configuration** or
   **Add new**. Follow the [Atlas setup guide](https://www.mongodb.com/docs/mcp-server/get-started/).
3. Choose **Project Read Only**, retain read-only mode and set a short
   secret lifetime. If the configuration uses an API access list, allow
   the HexDB server's outbound address. Check this separately from the
   database network rules.
4. Save the inbound client ID and secret from this
   [managed configuration](https://www.mongodb.com/docs/mcp-server/remote-mcp/access-models/).
   In the generated client example the values are named
   `MDB_MCP_API_CLIENT_ID` and `MDB_MCP_API_CLIENT_SECRET`.

## Connect and verify

Choose **MongoDB Atlas**. Enter just the two values in **Client ID** and
**Client secret**. HexDB exchanges them for temporary tokens and renews
those tokens. In **Clusters**, enter `projectID/clusterName` as one line.
The Atlas role covers the project, so keep this list narrow.

[Connect and approve](../README.md#check-the-connection) `atlas.cluster`
(tool `atlas-inspect-cluster`). In **Explore → Cluster status**, compare
the cluster, state, pause flag and MongoDB version with Atlas. A state of
`IDLE` alone does not tell you whether the cluster is paused. Check `paused`.

```json
{"operation":"atlas.cluster","input":{"cluster":"0123456789abcdef01234567/Cluster0"}}
```

After testing, remove the HexDB connection. In the configuration's
**View Details** menu revoke the temporary client secret. Delete the
configuration only if it was created exclusively for the test.

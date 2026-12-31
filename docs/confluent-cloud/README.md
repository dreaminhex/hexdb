# Confluent Cloud

**Live verification is pending.** This preset passed a simulated cluster
lookup. Keep the source limited to administrators until you can match
the result against a real cluster.

1. Open [Confluent Cloud](https://confluent.cloud/) and select the
   environment and Kafka cluster. Copy their IDs, for example `env-abc12`
   and `lkc-xyz34`. Record the cluster phase, cloud and region. No test
   messages or topics are needed.
2. Use a service account with only the access it needs to view that
   cluster. Create a dedicated [Cloud API key](https://docs.confluent.io/cloud/current/security/authenticate/workload-identities/service-accounts/api-keys/overview.html)
   for it. The key can exercise that account's permissions. Keep the
   secret private.
3. Choose **Confluent Cloud** in HexDB. It uses the
   [global MCP server](https://docs.confluent.io/cloud/current/ai/ai-tools/managed-mcp-server.html)
   at `https://api.confluent.cloud/mcp/v1`. Enter **Cloud API key** and
   **API secret** separately. A Kafka cluster key or regional Flink key
   won't work here. In **Kafka clusters**, enter `env-abc12/lkc-xyz34`.
4. [Connect and approve](../README.md#check-the-connection) `confluent.cluster`
   (tool `read_cluster`). In **Explore → Kafka cluster status**, compare
   the cluster ID, phase, cloud and region. HexDB excludes broker addresses
   and message contents. If the tool is missing, check the organization
   and key type before changing permissions.

## Direct read

```json
{"operation":"confluent.cluster","input":{"cluster":"env-abc12/lkc-xyz34"}}
```

Remove the test connection and revoke its dedicated Cloud API key when
finished. Review any temporary cluster separately for ongoing charges.

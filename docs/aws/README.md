# AWS Knowledge

Use this source to look up public AWS documentation. It has no access to
your AWS account, buckets or billing. The
[AWS Knowledge server](https://awslabs.github.io/mcp/servers/aws-knowledge-mcp-server)
accepts unauthenticated searches and applies rate limits.

1. In **Integrations → Tess sources → Add source**, choose **AWS**.
   HexDB supplies `https://knowledge-mcp.global.api.aws/`. Leave credentials
   and resource lists empty.
2. [Connect and approve](../README.md#check-the-connection) **Search AWS
   documentation** (`aws.search`, tool `aws___search_documentation`).
3. In **Explore**, search for `S3 lifecycle rules`. Open a result and
   confirm its title and link on `docs.aws.amazon.com`. Rankings may change.
   HexDB filters out links to other hosts.

The search terms go to AWS. Keep customer identifiers and secrets out
of the question. In Ask Tess, select the source and include the words
you want searched. If a search is throttled, wait before retrying.

## Direct read

```json
{"operation":"aws.search","input":{"query":"S3 lifecycle rules"}}
```

Delete the test source in HexDB when finished. There is no AWS key to revoke.

# GitHub

In HexDB 3.3.7, **GitHub** reads the latest published release of
[`dreaminhex/hexdb`](https://github.com/dreaminhex/hexdb/releases/latest).
That repository is fixed. The preset uses the [GitHub MCP server](https://github.com/github/github-mcp-server)
at `https://api.githubcopilot.com/mcp/x/repos/readonly`.

1. For a short test, create a dedicated [fine-grained personal access
   token](https://docs.github.com/en/authentication/keeping-your-account-and-data-secure/managing-your-personal-access-tokens)
   with an expiry and read-only access to public repositories. You can
   also use an existing [OAuth application](../README.md#oauth-sign-in)
   for individual sign-in.
2. Choose **GitHub** under **Add source**. Paste the credential into
   **Personal access token** or choose OAuth. Verify that the repository
   is `dreaminhex/hexdb`. Anyone allowed to use a shared token uses its
   provider identity for this read.
3. [Connect and approve](../README.md#check-the-connection)
   `github.latest_release` (tool `get_latest_release`).
   Open **Explore → Latest release**. Compare the tag, release name,
   publication time and link with the latest published release.
   Drafts and prereleases are rejected. Creating a tag alone does not
   make a release appear.

## Direct read

```json
{"operation":"github.latest_release","input":{"repository":"dreaminhex/hexdb"}}
```

Delete the test connection and revoke the dedicated token or app
authorization in GitHub.

# Linear

Check the status of one issue by its identifier. A test issue with a known
workflow state is enough.

1. Choose **Linear** and follow [OAuth sign-in](../README.md#oauth-sign-in)
   in the workspace that owns the issue. HexDB uses
   [Linear's read-only endpoint](https://linear.app/docs/mcp)
   at `https://mcp.linear.app/mcp/readonly` and requests the `read` scope.
2. Under **Issues Tess may read**, paste `ENG-12` or a link such as
   `https://linear.app/example/issue/ENG-12`. The identifier includes
   the team key and number. Start with one issue.
3. [Connect and approve](../README.md#check-the-connection) `linear.issue`
   (tool `get_issue`). In **Explore → Issue status**, compare the identifier
   and status with the issue in Linear. The read omits comments and the
   description.
4. If access fails, open that same issue in the signed-in workspace and
   verify the user's team access before changing the resource list.

## Direct read

```json
{"operation":"linear.issue","input":{"issue":"ENG-12"}}
```

This preset has only simulated coverage. Confirm a live read before adding
roles. Remove the test connection and revoke its OAuth grant.

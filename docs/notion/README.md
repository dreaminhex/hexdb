# Notion

This read can include the page's text. Choose a non-sensitive test page,
give it a distinct title and put a short sentence in the body so that you
can recognize both in the result.

1. Choose **Notion** and follow [OAuth sign-in](../README.md#oauth-sign-in)
   for a workspace where the test user can open that page. HexDB uses
   [Notion MCP](https://developers.notion.com/guides/mcp/get-started-with-mcp)
   at `https://mcp.notion.com/mcp`.
2. Use **Copy link** on the page. Paste it under **Pages Tess may read**.
   HexDB extracts the 32 hexadecimal digits of the page ID. A link to a
   database view or to a different page can identify the wrong resource.
3. [Connect and approve](../README.md#check-the-connection) `notion.page`
   (tool `notion-fetch`). Open **Explore → Page**. Compare the title and
   the start of the text with your test sentence. HexDB keeps up to 200
   title characters and 2,000 body characters.
4. If the page isn't returned, check the signed-in workspace, page access,
   ID and returned object type. The preset expects a page with text.

## Direct read

```json
{"operation":"notion.page","input":{"page":"0123456789abcdef0123456789abcdef"}}
```

This preset has only simulated coverage. Check the response with your own
page before adding roles. Remove the test connection and revoke its OAuth
authorization at the end of the test.

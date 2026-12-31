# Stripe

**Use a sandbox with a test invoice.** Pick an invoice with a known amount
due and currency. Never submit a live customer invoice to this test.
See [Stripe sandboxes](https://docs.stripe.com/sandboxes) and
[Stripe MCP](https://docs.stripe.com/mcp).

1. Choose **Stripe** and follow [OAuth sign-in](../README.md#oauth-sign-in)
   with access to the intended sandbox. HexDB connects to `https://mcp.stripe.com/`.
2. Under **Test invoices Tess may read**, paste a test invoice ID such as
   `in_example` or a Dashboard invoice link containing `/test/`.
   The resource stored by HexDB is `sandbox:in_example`.
3. [Connect and approve](../README.md#check-the-connection) `stripe.invoice`
   (tool `retrieve_invoice`). If discovery doesn't offer a compatible tool,
   keep it disabled. The read requires a matching invoice ID and
   `livemode: false` in the response.
4. In **Explore → Invoice status**, compare status, currency and amount due.
   `amount_minor` is in the currency's smallest unit. For USD, 1250 means
   $12.50. It is the amount due, which may differ from the invoice total.

## Direct read

```json
{"operation":"stripe.invoice","input":{"invoice":"sandbox:in_example"}}
```

This preset has only simulated coverage. Verify with your sandbox before
granting roles. Delete the test connection and revoke its OAuth authorization.

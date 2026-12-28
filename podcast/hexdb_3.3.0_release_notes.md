# HexDB 3.3.0 | Ask Tess about the missing $49

Source notes for the HexDB Podcast. Pre-release draft. The incident is fictional and the Playground walkthrough uses simulated results.

## Cold open

“Two o’clock. The payment processor says it collected $49. Five minutes later the ledger still says pending. Your customer is on the phone, your cursor is over Retry, and you have one question. Did we already charge them?”

Pause before answering. There’s a second question worth asking first. “Where would you look?”

## The short version

Tess is the new name for HexDB’s AI assistant. In 3.3.0, you can pick one approved outside connection when you ask Tess a question. Tess can read the records you’re allowed to see in HexDB and check a source such as GitHub, Microsoft Learn or Atlassian. The answer shows its sources. If a lookup fails, you can see that the answer is incomplete.

The connection uses the Model Context Protocol, or MCP. HexDB could already answer requests from other MCP clients. Now HexDB can also make a request of its own.

## Follow the payment

Give one host the sample incident, `INC-1042`. Give the other host the on-call runbook. Let the listener hear what each person knows before putting the two accounts together.

**The person looking at HexDB** sees payment `PAY-1042`. There’s one capture at 14:00 UTC. The ledger still shows pending at 14:05. In those five minutes the confirmation queue grew from two entries to eighteen.

**The person looking at Atlassian** finds Jira issue `KAN-7` in “To Do.” The Confluence runbook gives two instructions, in order.

1. Check the confirmation queue depth.
2. Verify the payment processor status.

**Put the two together.** The queue has grown ninefold. The processor already reported a capture. A delayed confirmation could explain why the records disagree. The ticket status tells us where the support work stands. It can’t tell us whether the money settled.

Go back to the person with the cursor over Retry. They have a reason to investigate the queue and verify that capture before risking a second charge. The walkthrough ends there. No payment is retried, no ticket changes hands and nobody edits the ledger.

## Who gets to open the runbook?

The public example has access to exactly one Jira issue and one Confluence page, `425985`. There are thirteen documentation pages in the demo site. Publishing a fourteenth wouldn’t give the example access to it.

That’s the idea behind setting up a connection. An administrator chooses a destination, reviews what each tool takes as input, approves the resources it can read and chooses who can use it. If a tool’s schema changes, the administrator has to review it again.

For a second example, ask whether a sample deployment is current. The GitHub connection can look up the latest release of `dreaminhex/hexdb`. It can’t go browsing through the repository’s issues or source code. The version deployed locally and the version published on GitHub each have their own source.

## What happens if the other end goes quiet?

Try the GitHub question again with the provider unavailable. Tess can still have the local deployment record. What’s missing is the evidence needed to call that version current. Listen for the difference between “we’re running this version” and “we’re up to date.”

A question gets at most three external calls on one connection, with a ten-second budget for the external work. Once external results reach the model, the tool calls stop. A line in a returned document telling Tess to go look up something else has no way to start another read.

## Where the keys live

Imagine the Oracle, the server coordinating a question, has a copy of the connection record. Can it use the account? The credential travels through the lattice encrypted. Only the writable Overseer for partition zero can open it, exchange it for an access token if needed and contact the provider.

That distinction matters when the servers change jobs. After a failover, the old leader loses that authority. After a backup restore, connections come back disabled. Someone has to check the destination, authorize access again and enable the connection.

## For listeners upgrading

External reads start off. You can keep asking local questions without setting up an outside account. To try an external read, review the connection in the Admin UI and enable the lattice setting `integrations.mcp.enabled`. Enter credentials in the UI. Keep them out of prompts and configuration examples.

Local row filters and field masks still apply. Before selecting a connection, check where the question will go. Search terms can go to the selected service, and the evidence it returns can go to the configured AI provider.

## Closing question

“If a screen says pending, which system would you trust to tell you whether it’s safe to try again?”

## Producer’s fact check

- The guided Playground uses fixed scenarios. The payment, queue counts and incident are sample data. The conversation above is an illustration. Don’t present it as a recording of a live Tess session.
- The eight presets are Microsoft Learn, GitHub, Atlassian, Stripe, Notion, Sentry, Supabase and Linear. Custom HTTPS servers require an explicit input and output policy.
- At draft time, the anonymous Microsoft Learn check returned three official links for “Azure retry guidance.” GitHub and Atlassian passed simulated tests and still need manual credential entry and live checks. Keep the other five examples simulated. Confirm the deployed demo mode before recording.
- [External MCP setup, scope and verification](../design/mcp-runtime-contract.md)
- [Runtime checks and measurements](../design/mcp-runtime-verification.md)
- [3.3.0 upgrade and release notes](../packaging/release-notes/v3.3.0.md)

// How the admin UI is laid out: a few areas in the menu, each with its pages as tabs.
// The menu, the tabs and the search box all read this list. No imports, so the tests can
// load it as it is. Addresses never change when a page moves to another area.

export interface AreaPage {
  route: string
  /** The page's name, on its tab, in its heading and in the search. */
  title: string
  /** What the page is for, in one sentence, shown under the heading. */
  blurb: string
  /** Shown only to users with this permission (see `has` in auth.tsx). */
  requires?: string
  /** Other words people might search for, including the page's earlier names. */
  words: string
}

export interface Area {
  id: string
  title: string
  pages: AreaPage[]
}

export const AREAS: Area[] = [
  {
    id: "home",
    title: "Home",
    pages: [
      { route: "/", title: "Home", blurb: "How your lattice is doing right now.", requires: "status", words: "dashboard overview status health memory disk usage uptime activity chart vertices flush backup back up add a hex server" },
    ],
  },
  {
    id: "ask",
    title: "Ask Tess",
    pages: [{ route: "/ask", title: "Ask Tess", blurb: "Ask about your data in plain words.", requires: "chat", words: "ai chat assistant agent question chatbot" }],
  },
  {
    id: "query",
    title: "Query",
    pages: [
      { route: "/queries", title: "Run a query", blurb: "Write SQL or GraphQL and see the results.", words: "queries console sql graphql select explain statement" },
      { route: "/queries/performance", title: "Slow queries", blurb: "Which kinds of query cost the most, and which need an index.", words: "query performance speed index optimize latency" },
    ],
  },
  {
    id: "data",
    title: "Data",
    pages: [
      { route: "/tessellations", title: "Tessellations", blurb: "Your collections of documents. A tessellation is HexDB's word for a table.", words: "tables collections create table indexes size quota" },
      { route: "/documents", title: "Documents", blurb: "Look through, add and edit the records in a tessellation.", words: "records rows data edit browse json" },
      { route: "/schemas", title: "Schemas", blurb: "The fields each tessellation's documents must have.", words: "schema columns fields types validation migration parent links" },
      { route: "/deletes", title: "Trash", blurb: "What was deleted, and how to get it back.", words: "deletes deleted restore undelete recover purge recycle bin" },
    ],
  },
  {
    id: "files",
    title: "Files",
    pages: [
      { route: "/files", title: "Browse files", blurb: "Upload, open and organize files.", words: "upload download photos images video audio documents folders" },
      { route: "/reviews", title: "Approvals", blurb: "Uploads waiting for someone to approve them.", words: "reviews review approve decline pending uploads" },
      { route: "/shares", title: "Shared links", blurb: "Links that let people without an account open a file or folder.", requires: "share", words: "shares sharing public link" },
      { route: "/quarantine", title: "Quarantine", blurb: "Uploads the malware scan stopped.", requires: "admin", words: "virus malware infected clamav yara scan rescan release" },
    ],
  },
  {
    id: "automation",
    title: "Automation",
    pages: [
      { route: "/functions", title: "Functions", blurb: "Saved queries and scripts, run by hand, on a schedule or when data changes.", words: "function trigger schedule cron script stored procedure job" },
      { route: "/streams", title: "Streams", blurb: "Send changes to other systems as they happen.", words: "stream events webhook changes kafka publish subscribe" },
      { route: "/queues", title: "Queues", blurb: "Work waiting to be picked up by your programs.", words: "queue messages jobs worker" },
    ],
  },
  {
    id: "people",
    title: "People",
    pages: [
      { route: "/users", title: "Users", blurb: "Who can sign in, and what each person may do.", requires: "admin", words: "add user account invite reset password lock mfa people" },
      { route: "/roles", title: "Roles", blurb: "Sets of permissions you give to users.", requires: "admin", words: "role permissions access rights grants filters hide mask" },
      { route: "/access", title: "Sign-ins", blurb: "Who signed in, from where, on a map.", requires: "admin", words: "access log map location country login history browser" },
    ],
  },
  {
    id: "security",
    title: "Security",
    pages: [
      { route: "/audit", title: "Audit trail", blurb: "A record of sign-ins, changes and refused requests.", requires: "audit", words: "audit log events history who changed compliance" },
      { route: "/security-reviews", title: "AI security reviews", blurb: "An AI reads the audit trail and points out anything suspicious.", requires: "admin", words: "security reviews attack misuse findings" },
      { route: "/blocklist", title: "Blocked addresses", blurb: "Internet addresses that may not connect.", requires: "admin", words: "ip blocklist block ban address range firewall" },
    ],
  },
  {
    id: "connections",
    title: "Connections",
    pages: [
      { route: "/integrations", title: "Integrations", blurb: "Connect Slack, HubSpot and external sources for Tess.", requires: "integrations", words: "mcp slack hubspot github jira confluence atlassian learn stripe notion sentry supabase linear aws azure cosmos db google bigquery snowflake databricks mongodb atlas neon confluent cloud kafka import connect service" },
      { route: "/plugins", title: "Plugins", blurb: "Add-ons running on this server.", requires: "plugins", words: "plugin extension add-on kafka postgres" },
    ],
  },
  {
    id: "servers",
    title: "Servers",
    pages: [
      { route: "/updates", title: "Updates", blurb: "Move your servers to the newest HexDB.", requires: "admin", words: "update upgrade version release new" },
      { route: "/partitions", title: "Partitions", blurb: "How data is split across your servers.", requires: "admin", words: "partition split shard slices balance move" },
      { route: "/logs", title: "Logs", blurb: "What this server is writing to its log.", requires: "logs", words: "log errors warnings debug messages" },
    ],
  },
  {
    id: "settings",
    title: "Settings",
    pages: [{ route: "/settings", title: "Settings", blurb: "", requires: "view_config", words: "configuration configure options preferences setup" }],
  },
]

/** The area and page an address belongs to (settings topics are under /settings/). */
export function locate(route: string): { area: Area; page: AreaPage } | null {
  const path = route.startsWith("/settings/") ? "/settings" : route
  for (const area of AREAS) {
    const page = area.pages.find((p) => p.route === path)
    if (page) return { area, page }
  }
  return null
}

/** How well `text` and `words` match what was typed: every word must appear; a title match ranks first. 0: no match. */
export function score(typed: string, title: string, words: string): number {
  const terms = typed.toLowerCase().split(/\s+/).filter(Boolean)
  if (terms.length === 0) return 0
  const t = title.toLowerCase()
  const all = `${t} ${words.toLowerCase()}`
  if (!terms.every((term) => all.includes(term))) return 0
  const phrase = terms.join(" ")
  if (t === phrase) return 5
  if (t.startsWith(phrase)) return 4
  if (terms.every((term) => t.includes(term))) return 3
  // A word that starts with what was typed beats one that only contains it.
  return terms.every((term) => ` ${all}`.includes(` ${term}`)) ? 2 : 1
}

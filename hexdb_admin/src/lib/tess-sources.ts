import type { AnswerSource, McpChoice } from "./api"

// A page reference is explicit. A number in an order, metric or date alone
// must never be enough to send a question to an external provider.
function pageIds(q: string) {
  return [...q.matchAll(/\b(?:pages?(?:\s*id)?|pageid)\s*(?:[:=#/]\s*)?([1-9]\d{0,19})\b/gi)].map((m) => m[1])
}

/** Bind short follow-ups to a verified result, never to the model's prose.
 * Every read still goes through the server's current access checks. */
export function pageContext(q: string, sources: McpChoice[], previous?: AnswerSource[]) {
  if (pageIds(q).length || /\b\d+\b|\b(?:github|jira|lattice|database|collection|table|local)\b/i.test(q)) return
  const refersToPage = /\b(this|the|that) (?:confluence )?page\b/i.test(q)
  if (!refersToPage && !/\b(its (?:title|name|link|url)|(?:on|in|to|read|summarize|open) it|it called)\b/i.test(q)) return
  const last = previous?.filter((s) => s.kind === "external")
  if (last?.length === 1 && last[0].ok) {
    const item = last[0]
    const id = item.operation === "confluence.page" ? item.resource : item.operation === "confluence.space" && item.links.length === 1 ? pageIds(item.links[0]?.url ?? "")[0] : null
    const source = sources.find((s) => s.id === item.connection && s.provider === "atlassian")
    if (source && id && (source.resources?.includes("page:" + id) || source.operations?.includes("confluence.space"))) return { source, id }
  }
  if (!refersToPage || previous?.length) return
  const pages = sources.filter((s) => s.provider === "atlassian").flatMap((source) => (source.resources ?? []).filter((r) => r.startsWith("page:")).map((r) => ({ source, id: r.slice(5) })))
  return pages.length === 1 ? pages[0] : undefined
}

/** Pick at most one source. No free-text search, custom tool, or implicit
 * cross-provider read is enabled by a phrase in the question. */
export function candidates(question: string, sources: McpChoice[]): McpChoice[] {
  const q = question.toLowerCase()
  const pages = pageIds(q)
  const jira = /\b(jira|backlog|(?:open|outstanding|unresolved|active) (?:issues|tickets)|board \d+)\b/.test(q)
  const wiki = /\bconfluence\b/.test(q) || pages.length > 0
  const github = /\bgithub\b|\b(?:latest|newest|last) (?:hexdb )?release\b/.test(q)
  const atlassian = jira || wiki || /\batlassian\b/.test(q)
  const tokens = q.split(/[^a-z0-9_-]+/)
  const exact = (s: McpChoice) => s.provider === "atlassian" && s.resources?.some((r) =>
    (r.startsWith("issue:") && tokens.includes(r.slice(6).toLowerCase())) ||
    (r.startsWith("page:") && (pages.includes(r.slice(5)) || (wiki && tokens.includes(r.slice(5))))))
  const matches = sources.filter((s) => s.provider === "github" ? github : s.provider === "atlassian" && (atlassian || exact(s)))
  if (github || matches.length <= 1) return matches
  const granted = matches.filter(exact)
  if (granted.length) return granted
  const capable = matches.filter((s) => (!jira || s.operations?.includes("jira.board")) && (!wiki || s.operations?.includes("confluence.space")))
  return capable.length ? capable : matches
}

export function scopeSummary(source: McpChoice): string {
  if (source.provider === "github") return source.resources?.length ? "Latest release · " + source.resources.join(", ") : "Latest GitHub release"
  if (source.provider !== "atlassian") {
    const resources = source.resources ?? []
    const extra = resources.length > 3 ? " +" + (resources.length - 3) + " more" : ""
    return [source.provider_name, ...resources.slice(0, 3)].join(" · ") + extra
  }
  const list = source.resources ?? []
  const parts = list.slice(0, 6).map((r) => r.replace("board:", "Jira board ").replace("space:", "Confluence space ").replace("issue:", "").replace("page:", "page "))
  if (list.length > parts.length) parts.push(`+${list.length - parts.length} more`)
  return parts.join(" · ") || "Jira and Confluence"
}

export interface ReadChoice {
  operation: string
  resource: string
  label: string
  detail: string
}

const presets: Record<string, [string, string]> = {
  "github.latest_release": ["Latest release", "GitHub"],
  "stripe.invoice": ["Invoice status", "Stripe sandbox"],
  "notion.page": ["Page", "Notion"],
  "sentry.issue": ["Issue summary", "Sentry"],
  "supabase.tables": ["Table names", "Supabase"],
  "linear.issue": ["Issue status", "Linear"],
  "cosmos.containers": ["Container names", "Azure Cosmos DB"],
  "bigquery.table": ["Table columns", "Google BigQuery"],
  "snowflake.table": ["Table columns", "Snowflake"],
  "databricks.table": ["Unity Catalog columns", "Databricks"],
  "atlas.cluster": ["Cluster status", "MongoDB Atlas"],
  "neon.project": ["Project details", "Neon"],
  "confluent.cluster": ["Kafka cluster status", "Confluent Cloud"],
}

export const isDocumentationSearch = (operation: string) => operation === "learn.search" || operation === "aws.search"

export function readChoices(c: McpChoice): ReadChoice[] {
  const choices: ReadChoice[] = []
  const allowed = new Set(c.operations)
  for (const operation of allowed) {
    if (isDocumentationSearch(operation)) {
      choices.push({ operation, resource: "", label: "Search documentation", detail: operation === "aws.search" ? "AWS documentation" : "Microsoft Learn" })
    }
  }
  for (const resource of c.resources ?? []) {
    if (c.provider === "atlassian") {
      const [kind, id] = resource.split(":")
      const op = ({ board: "jira.board", issue: "jira.issue", space: "confluence.space", page: "confluence.page" } as Record<string, string>)[kind]
      if (!op || !id || !allowed.has(op)) continue
      const [label, detail] = kind === "board" ? ["Open issues", "Jira board " + id] : kind === "space" ? ["Published pages", "Confluence space " + id] : kind === "issue" ? [id, "Jira issue"] : ["Page " + id, "Confluence"]
      choices.push({ operation: op, resource: id, label, detail })
    } else {
      for (const operation of allowed) {
        if (!presets[operation]) continue
        const [label, detail] = presets[operation]
        choices.push({ operation, label, detail: detail + " · " + resource, resource })
      }
    }
  }
  return choices
}

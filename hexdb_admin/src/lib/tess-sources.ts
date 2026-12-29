import type { McpChoice } from "./api"

/** Pick at most one source. No free-text search, custom tool, or implicit
 * cross-provider read is enabled by a phrase in the question. */
export function candidates(question: string, sources: McpChoice[]): McpChoice[] {
  const q = question.toLowerCase()
  const jira = /\b(jira|backlog|(?:open|outstanding|unresolved|active) (?:issues|tickets)|board \d+)\b/.test(q)
  const wiki = /\bconfluence\b/.test(q)
  const github = /\bgithub\b|\b(?:latest|newest|last) (?:hexdb )?release\b/.test(q)
  const atlassian = jira || wiki || /\batlassian\b/.test(q)
  const tokens = q.split(/[^a-z0-9_-]+/)
  const matches = sources.filter((s) => {
    if (s.provider === "github") return github
    if (s.provider !== "atlassian") return false
    return atlassian || s.resources?.some((r) => r.startsWith("issue:") && tokens.includes(r.slice(6).toLowerCase()))
  })
  if (github && atlassian || matches.length <= 1) return matches
  const exact = matches.filter((s) => s.resources?.some((r) => r.startsWith("issue:") && tokens.includes(r.slice(6).toLowerCase())))
  if (exact.length) return exact
  const capable = matches.filter((s) => (!jira || s.operations?.includes("jira.board")) && (!wiki || s.operations?.includes("confluence.space")))
  return capable.length ? capable : matches
}

export function scopeSummary(source: McpChoice): string {
  if (source.provider === "github") return "Latest release · dreaminhex/hexdb"
  if (source.provider !== "atlassian") return source.provider_name
  const list = source.resources ?? []
  const parts = list.slice(0, 6).map((r) => r.replace("board:", "Jira board ").replace("space:", "Confluence space ").replace("issue:", "").replace("page:", "page "))
  if (list.length > parts.length) parts.push(`+${list.length - parts.length} more`)
  return parts.join(" · ") || "Jira and Confluence"
}

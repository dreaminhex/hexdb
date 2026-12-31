// People paste links. The server wants what they point at: an approved board, space, issue or page.

export interface Items {
  /** What the server stores for each item. */
  resources: string[]
  /** What couldn't be read, with why. */
  problems: string[]
  /** The Atlassian site the links are on, if there were any. */
  site: string | null
}

const link = (text: string): URL | null => {
  try {
    const url = new URL(/^https?:\/\//i.test(text) ? text : `https://${text}`)
    return url.hostname.includes(".") ? url : null
  } catch {
    return null
  }
}

/** An Atlassian site, from however it was written: a link, a bare name, or .com for .net. */
export function atlassianSite(text: string): string | null {
  const given = text.trim().toLowerCase()
  if (!given) return null
  const host = /^[a-z0-9-]+$/.test(given) ? `${given}.atlassian.net` : (link(given)?.hostname ?? "")
  const name = /^([a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?)\.atlassian\.(?:net|com)$/.exec(host)?.[1]
  return name && name !== "www" && name !== "id" ? `${name}.atlassian.net` : null
}

const ISSUE = /^[A-Z][A-Z0-9_]{1,31}-[1-9][0-9]{0,19}$/
const NUMBER = /^[1-9][0-9]{0,19}$/

function atlassianItem(text: string): { resource: string; site: string | null } | string {
  const board = /^board:([1-9]\d{0,9})$/i.exec(text)?.[1]
  if (board && Number(board) <= 4294967295) return { resource: `board:${board}`, site: null }
  const space = /^space:([A-Za-z][\w-]{0,63}|[1-9]\d{0,19})$/i.exec(text)?.[1]
  if (space) return { resource: `space:${space}`, site: null }
  const plain = text.replace(/^(jira|confluence):/i, "")
  if (ISSUE.test(plain.toUpperCase())) return { resource: `jira:${plain.toUpperCase()}`, site: null }
  if (NUMBER.test(plain) || /^[1-9][0-9]*\/[1-9][0-9]*$/.test(plain)) return { resource: `confluence:${plain}`, site: null }
  const url = link(text)
  const site = url && atlassianSite(url.hostname)
  if (!url || !site || url.username || url.password || url.port) return "isn't an Atlassian board, space, issue or page"
  const page = /\/pages\/(?:edit-v2\/|edit\/)?([1-9][0-9]{0,19})(?:\/|$)/.exec(url.pathname)?.[1] ?? (url.pathname.startsWith("/wiki/") ? url.searchParams.get("pageId") : null)
  if (page && NUMBER.test(page)) return { resource: `confluence:${page}`, site }
  if (/^\/wiki\/x\//.test(url.pathname)) return "is a short link. Open it and paste the address it takes you to"
  const issue = (/\/(?:browse|issues)\/([A-Za-z][A-Za-z0-9_]*-[0-9]+)(?:\/|$)/.exec(url.pathname)?.[1] ?? url.searchParams.get("selectedIssue") ?? "").toUpperCase()
  if (ISSUE.test(issue)) return { resource: `jira:${issue}`, site }
  const boardId = /\/boards\/([1-9]\d{0,9})(?:\/|$)/.exec(url.pathname)?.[1] ?? url.searchParams.get("rapidView")
  if (boardId && NUMBER.test(boardId) && Number(boardId) <= 4294967295) return { resource: `board:${boardId}`, site }
  const spaceKey = /^\/wiki\/spaces\/([A-Za-z][\w-]{0,63}|[1-9]\d{0,19})(?:\/overview)?\/?$/.exec(url.pathname)?.[1]
  if (spaceKey) return { resource: `space:${spaceKey}`, site }
  return "doesn't point to a board, space, issue or page"
}

function item(provider: string, text: string): string | null {
  const url = link(text)
  const path = url?.pathname ?? ""
  switch (provider) {
    case "azure-cosmos-db":
      return text.length <= 96 && /^[A-Za-z0-9_-]+(?:\.[A-Za-z0-9_-]+)*$/.test(text) ? text : null
    case "google-bigquery":
    case "snowflake":
    case "databricks":
      return /^[A-Za-z0-9_-]{1,96}(?:\.[A-Za-z0-9_-]{1,96}){2}$/.test(text) ? text : null
    case "mongodb-atlas":
      return /^[a-fA-F0-9]{24}\/[A-Za-z0-9_-]{1,96}$/.test(text) ? text : null
    case "neon":
      return /^[a-z0-9](?:[a-z0-9-]{0,58}[a-z0-9])?$/.test(text) ? text : null
    case "confluent-cloud":
      return /^env-[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\/lkc-[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/.test(text) ? text : null
    case "stripe": {
      const id = /(?:^|\/|:)(in_[A-Za-z0-9_-]+)$/.exec(text.split(/[?#]/)[0])?.[1]
      // Stripe's own links say whether they're for test data.
      return id && !(url?.hostname === "dashboard.stripe.com" && !/\/test\//.test(path)) ? `sandbox:${id}` : null
    }
    case "notion":
      return /([0-9a-f]{32})$/i.exec(text.split(/[?#]/)[0].replace(/-/g, ""))?.[1].toLowerCase() ?? null
    case "linear":
      return (/(?:^|\/issue\/)([A-Za-z0-9]{1,24}-[0-9]{1,18})(?:\/|$)/.exec(url?.hostname === "linear.app" ? path : text)?.[1] ?? "").toUpperCase() || null
    case "supabase": {
      const id = /(?:^|\/project\/|:)([a-z0-9]{20})(?:\/|$)/.exec(url?.hostname === "supabase.com" ? path : text)?.[1]
      return id ? `development:${id}` : null
    }
    default:
      return text
  }
}

/** Read what was pasted, one item per line. */
export function readItems(provider: string, text: string): Items {
  const found: Items = { resources: [], problems: [], site: null }
  for (const line of text.split(/[\s,]+/).filter(Boolean)) {
    if (provider === "atlassian") {
      const read = atlassianItem(line)
      if (typeof read === "string") {
        found.problems.push(`${line} ${read}.`)
        continue
      }
      if (read.site && found.site && read.site !== found.site) {
        found.problems.push(`${line} is on another site. One connection reads one site.`)
        continue
      }
      found.site ??= read.site
      if (!found.resources.includes(read.resource)) found.resources.push(read.resource)
    } else {
      const resource = item(provider, line)
      if (!resource) found.problems.push(`${line} isn't something this server can read.`)
      else if (!found.resources.includes(resource)) found.resources.push(resource)
    }
  }
  if (provider === "neon" && found.resources.length > 1) found.problems.push("Use a separate connection for each Neon project.")
  return found
}

/** The part of a stored list a person would recognize: not the site or its cloud ID. */
export const itemsOf = (resources: string[]) => resources.filter((r) => !/^(site|cloud):/.test(r))

export const siteOf = (resources: string[]) => resources.find((r) => r.startsWith("site:"))?.slice(5) ?? ""

/** A stored item, in words. */
export function itemName(resource: string): string {
  const [kind, id] = resource.includes(":") ? resource.split(":", 2) : ["", resource]
  if (kind === "board") return `Jira board ${id}`
  if (kind === "space") return `Confluence space ${id}`
  if (kind === "confluence") return `page ${id.split("/").at(-1)}`
  return id
}

/** A stored item as the link or name someone would paste. */
export function itemLink(resource: string, site: string): string {
  if (site && resource.startsWith("jira:")) return `https://${site}/browse/${resource.slice(5)}`
  if (site && resource.startsWith("confluence:")) return `https://${site}/wiki/pages/viewpage.action?pageId=${resource.split("/").at(-1)?.replace("confluence:", "")}`
  return resource.replace(/^(sandbox|development):/, "")
}

/** What to store for a site and its items, keeping what's already known about them. */
export function atlassianResources(site: string, items: string[], before: string[] = []): string[] {
  const same = siteOf(before) === site
  const known = same ? before.filter((r) => r.startsWith("cloud:")) : []
  // A page may have been pinned to its space; the link doesn't say so.
  const pinned = (r: string) => (same && before.find((b) => b.startsWith("confluence:") && b.endsWith(`/${r.slice("confluence:".length)}`))) || r
  return [`site:${site}`, ...known, ...items.map((r) => (r.startsWith("confluence:") ? pinned(r) : r))]
}

/** Keep the three access levels separate. A page URL in a space field must
 * never silently grant its parent space (likewise for an issue on a board). */
export function accessText(boards: string, spaces: string, individual: string): string {
  const entries = (text: string, kind: string) => text.split(/[\s,]+/).filter(Boolean).map((token) => {
    const value = kind && !token.includes("/") && !token.includes(":") ? `${kind}:${token}` : token
    const parsed = atlassianItem(value)
    if (typeof parsed === "string") return value
    const prefix = parsed.resource.split(":")[0]
    return (kind ? prefix === kind : ["jira", "confluence"].includes(prefix)) ? value : `invalid:${token}`
  })
  return [...entries(boards, "board"), ...entries(spaces, "space"), ...entries(individual, "")].join("\n")
}

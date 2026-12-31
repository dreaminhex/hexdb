import { useState } from "react"
import { IconArrowLeft, IconArrowRight, IconBooks, IconBrandGithub, IconChevronRight, IconCompass, IconExternalLink, IconFileText, IconLayoutKanban, IconLoader2, IconSearch } from "@tabler/icons-react"

import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle, DialogTrigger } from "@/components/ui/dialog"
import { Input } from "@/components/ui/input"
import { api, errorMessage, type McpChoice, type SourcePreview } from "@/lib/api"
import { isDocumentationSearch, readChoices, type ReadChoice } from "@/lib/tess-sources"

type Pick = { source: McpChoice; read: ReadChoice }
type Props = {
  only?: string
  disabled?: boolean
  onAsk?: (connection: string, question: string) => void
}

function glyph(operation: string) {
  if (operation.startsWith("jira.")) return IconLayoutKanban
  if (operation.startsWith("confluence.")) return IconBooks
  if (operation.startsWith("github.")) return IconBrandGithub
  return IconFileText
}

function explanation(code: string | null) {
  switch (code) {
    case "mcp_denied": return "The account connected to this source does not have permission to read this item."
    case "mcp_invalid_response": return "The source replied, but HexDB couldn't verify the data. Check the approved read in Integrations."
    case "mcp_reauthorization_required": return "Sign in to this source again in Integrations."
    case "mcp_tool_changed": return "The provider changed this read. An administrator can review it in Integrations."
    case "mcp_throttled": return "The source is limiting requests. Try again later."
    default: return null
  }
}

function fieldValue(value: unknown) {
  if (!Array.isArray(value)) return String(value)
  if (!value.length) return "None"
  return value.map(item => {
    if (typeof item?.name === "string" && Array.isArray(item.columns)) {
      return item.name + " · " + item.columns.join(", ")
    }
    return String(item)
  }).join("\n")
}

function DocumentationSearch({ name, onSearch }: { name: string; onSearch: (terms: string) => void }) {
  const [terms, setTerms] = useState("")
  return (
    <form className="flex gap-2 p-3" onSubmit={e => {
      e.preventDefault()
      e.stopPropagation()
      if (terms.trim()) onSearch(terms.trim())
    }}>
      <Input aria-label={name + " search"} placeholder={"Search " + name} value={terms} onChange={e => setTerms(e.target.value)} maxLength={300} />
      <Button type="submit" disabled={!terms.trim()}>Search</Button>
    </form>
  )
}

function Results({ result }: { result: SourcePreview }) {
  const [filter, setFilter] = useState("")
  const [status, setStatus] = useState("")
  if (!result.content) return <p role="alert" className="text-destructive text-sm">{explanation(result.code) ?? result.message ?? "This read failed."}</p>
  const content = result.content
  const board = result.operation === "jira.board"
  const list = board ? content.open_issues : content.pages ?? content.results
  const links = new Map(result.links.filter(l => /^https:\/\//i.test(l.url)).map(l => [l.title, l.url]))
  if (!Array.isArray(list)) {
    return (
      <div className="grid gap-3 text-sm">
        <dl className="divide-y rounded-lg border px-4">
          {Object.entries(content).map(([key, v]) => v != null && key !== "url" && key !== "truncated" && (
            <div key={key} className="grid min-w-0 gap-1 py-3 sm:grid-cols-[7rem_1fr] sm:gap-3">
              <dt className="text-muted-foreground capitalize">{key.replaceAll("_", " ")}</dt>
              <dd className="min-w-0 break-words whitespace-pre-wrap">{fieldValue(v)}</dd>
            </div>
          ))}
        </dl>
        {content.truncated === true && <p className="text-muted-foreground text-xs">Only the first 100 names are shown.</p>}
        {[...links].map(([title, url]) => <a className="inline-flex items-center gap-1 underline underline-offset-4" href={url} key={url} target="_blank" rel="noreferrer">{title}<IconExternalLink className="size-4" /></a>)}
      </div>
    )
  }
  const rows = list as { key?: string; id?: string; status?: string; title?: string; summary?: string; url?: string; text?: string }[]
  const query = filter.trim().toLowerCase()
  const filtered = rows.filter(r => (!status || r.status === status) && [r.key, r.id, r.title, r.summary, r.status, r.text].some(v => v?.toLowerCase().includes(query)))
  const space = result.operation === "confluence.space"
  const noun = (board ? "open issue" : space ? "published page" : "result") + (rows.length === 1 ? "" : "s")
  return (
    <div className="flex min-h-0 flex-col gap-3">
      <div className="flex flex-wrap items-center gap-2">
        <Input className="min-w-36 flex-1" value={filter} placeholder={board ? "Filter by key, summary or status" : space ? "Filter by title or ID" : "Filter by title or text"} aria-label="Filter results" onChange={e => setFilter(e.target.value)} />
        {board && <select value={status} onChange={e => setStatus(e.target.value)} aria-label="Filter by status" className="bg-background border-input h-9 max-w-full rounded-lg border px-3 text-sm">
          <option value="">All statuses</option>
          {[...new Set(rows.map(row => row.status))].map(s => <option key={s}>{s}</option>)}
        </select>}
      </div>
      <p role="status" className="text-muted-foreground text-xs">{filtered.length === rows.length ? rows.length : filtered.length + " of " + rows.length} {noun}{content.may_have_more ? " · First page only" : ""}</p>
      {filtered.length === 0 ? <p className="rounded-lg border p-5 text-center text-sm">{rows.length ? "No matches. Try another filter." : "No " + noun + " were returned."}</p> :
        <ul className="min-h-0 divide-y overflow-y-auto overscroll-contain rounded-lg border">
          {filtered.map((row,i) => {
            const key = row.key ?? row.id ?? row.title ?? ""
            const href = isDocumentationSearch(result.operation) ? result.links.find(l => l.url === row.url && /^https:\/\//i.test(l.url))?.url : links.get(key)
            const inner = <>
              <div className="min-w-0 flex-1">
                {row.key && <span className="text-muted-foreground block pb-1 font-mono text-xs">{row.key}</span>}
                <span className="text-sm font-medium break-words">{row.summary ?? row.title}</span>
                {row.text && <p className="text-muted-foreground mt-1 line-clamp-3 text-xs leading-relaxed">{row.text}</p>}
              </div>
              {row.status && <Badge className="max-w-[35%] whitespace-normal" variant="secondary">{row.status}</Badge>}
              {href && <IconExternalLink className="text-muted-foreground size-4 shrink-0" aria-label="Opens in a new tab" />}
            </>
            return <li key={key + i}>{href ?
              <a href={href} className="hover:bg-muted/70 flex items-center gap-3 px-4 py-3" target="_blank" rel="noreferrer">{inner}</a> :
              <div className="flex items-center gap-3 px-4 py-3">{inner}</div>}</li>
          })}
        </ul>}
    </div>
  )
}

function questionFor(read: ReadChoice) {
  switch (read.operation) {
    case "jira.board": return "What are our open Jira issues on board " + read.resource + "?"
    case "jira.issue": return "What is the status of Jira issue " + read.resource + "?"
    case "confluence.space": return "List Confluence pages in space " + read.resource
    case "confluence.page": return "What’s on Confluence page " + read.resource + "?"
    case "github.latest_release": return "What's the latest GitHub release for " + read.resource + "?"
    case "aws.search":
    case "learn.search": return read.resource
    default: return "Show " + read.label.toLowerCase() + " for " + read.resource
  }
}

export function SourceExplorer({ only, disabled, onAsk }: Props) {
  const [open, setOpen] = useState(false)
  const [sources, setSources] = useState<McpChoice[]>([])
  const [pick, setPick] = useState<Pick>()
  const [result, setResult] = useState<SourcePreview>()
  const [loading, setLoading] = useState(false)
  const [error, setError] = useState("")
  const [filter, setFilter] = useState("")
  const load = async () => {
    setSources([])
    setLoading(true)
    setError("")
    setPick(undefined)
    setResult(undefined)
    setFilter("")
    try {
      const status = await api.chatStatus()
      setSources((status.mcp_connections ?? []).filter(s => !only || s.id === only))
    } catch (e) { setError(errorMessage(e)) } finally { setLoading(false) }
  }
  const preview = async (source: McpChoice, read: ReadChoice) => {
    setPick({source,read})
    setResult(undefined)
    setLoading(true)
    setError("")
    try {
      const data = await api.previewSource(source.id, read.operation, read.resource)
      if (!data || data.operation !== read.operation) throw new Error("This server doesn't support a preview for this read.")
      setResult(data)
    } catch (e) { setError(errorMessage(e)) } finally { setLoading(false) }
  }
  const groups = sources.map(source => {
    const reads = readChoices(source)
    return {source, reads:reads.filter(r => [source.label,r.detail,r.label].join(" ").toLowerCase().includes(filter.trim().toLowerCase())),empty: !reads.length}
  }).filter(g=>g.reads.length || (g.empty && !filter))
  return (
    <Dialog open={open} onOpenChange={v => {setOpen(v); if(v) void load()}}>
      <DialogTrigger asChild>
        <Button type="button" variant="outline" size="sm" disabled={disabled || loading}><IconCompass />Explore{only ? "" : " sources"}</Button>
      </DialogTrigger>
      <DialogContent className="flex max-h-[min(82dvh,44rem)] min-w-0 flex-col gap-4 overflow-hidden p-4 sm:max-w-2xl sm:p-6">
        <DialogHeader className="pr-6 text-left">
          <DialogTitle className="flex items-center gap-2">{pick && <Button type="button" variant="ghost" size="icon" aria-label="Back to sources" disabled={loading} onClick={() => {setPick(undefined);setError("");setResult(undefined)}}><IconArrowLeft /></Button>}{pick?.read.label ?? "Explore sources"}</DialogTitle>
          <DialogDescription>{pick ? pick.source.label + " · " + pick.read.detail : "Choose an approved read to see live results. Previews use no AI tokens."}</DialogDescription>
        </DialogHeader>
        {loading && <p role="status" className="text-muted-foreground flex items-center gap-2 py-5 text-sm"><IconLoader2 className="size-4 animate-spin" />{pick ? "Reading " + pick.source.label + "…" : "Checking access…"}</p>}
        {error && <p role="alert" className="text-destructive text-sm">{error}</p>}
        {!pick && !loading && !error && <>
          {sources.length > 0 && <div className="relative"><IconSearch className="text-muted-foreground absolute top-2.5 left-3 size-4" /><Input aria-label="Find an approved read" placeholder="Find a source, board, space or item" className="pl-9" value={filter} onChange={e => setFilter(e.target.value)} /></div>}
          {!groups.length && <p className="text-muted-foreground py-5 text-center text-sm">{sources.length ? "No matching reads." : "No approved reads are available to this account. Check access and chat permissions in Integrations."}</p>}
          <div className="grid min-h-0 gap-5 overflow-y-auto overscroll-contain pr-1">
            {groups.map(({source,reads}) => (
              <section key={source.id} className="grid min-w-0 gap-2">
                <h3 className="text-muted-foreground text-xs font-medium">{source.label}</h3>
                {source.state !== "ready" ? <p className="text-sm">Sign in to this source in Integrations to preview it.</p> :
                  !reads.length ? <p className="text-sm">Ask Tess about this source using an approved resource. Custom reads are available in chat.</p> :
                    <div className="divide-y rounded-xl border">
                      {reads.map(read => {
                        const Icon = glyph(read.operation)
                        if (isDocumentationSearch(read.operation)) return (
                          <DocumentationSearch key={read.operation} name={read.detail} onSearch={resource => void preview(source, {...read, resource})} />
                        )
                        return <button className="hover:bg-muted/60 focus-visible:bg-muted flex w-full items-center gap-3 rounded-lg p-3 text-left" key={read.operation+read.resource} type="button" onClick={() => void preview(source,read)}>
                          <span className="bg-muted flex size-9 shrink-0 items-center justify-center rounded-lg"><Icon className="size-5" /></span>
                          <span className="grid min-w-0 flex-1 gap-1"><span className="text-sm font-medium">{read.label}</span><span className="text-muted-foreground truncate text-xs">{read.detail}</span></span>
                          <IconChevronRight className="text-muted-foreground size-4" />
                        </button>
                      })}
                    </div>}
              </section>
            ))}
          </div>
        </>}
        {pick && result && <div className="flex min-h-0 flex-col overflow-y-auto"><Results result={result} /></div>}
        {pick && !loading && <div className="flex flex-wrap justify-between gap-2 border-t pt-4">
          <Button variant="outline" type="button" onClick={() => void preview(pick.source,pick.read)}>{error || !result?.content ? "Try again" : "Refresh"}</Button>
          {onAsk && result?.content && <Button type="button" onClick={() => { setOpen(false); onAsk(pick.source.id,questionFor(pick.read)) }}>Ask Tess<IconArrowRight /></Button>}
        </div>}
      </DialogContent>
    </Dialog>
  )
}

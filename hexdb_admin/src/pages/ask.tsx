import { Fragment, useEffect, useLayoutEffect, useRef, useState, type ReactNode } from "react"
import { IconAlertTriangle, IconArrowDown, IconArrowUpRight, IconExternalLink, IconSend, IconTool, IconTrash } from "@tabler/icons-react"

import { SettingsLink } from "@/components/settings-link"
import { SourceExplorer } from "@/components/source-explorer"
import { McpSignIn } from "@/components/mcp-sign-in"
import { TessIcon } from "@/components/tess-icon"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Card, CardContent } from "@/components/ui/card"
import { candidates, pageContext, scopeSummary } from "@/lib/tess-sources"
import { api, errorMessage, type AnswerSource, type ChatAnswer, type ChatStatus, type McpChoice } from "@/lib/api"
import { formatNumber } from "@/lib/format"
import { cn } from "@/lib/utils"

interface Message {
  role: "user" | "assistant"
  content: string
  steps?: ChatAnswer["steps"]
  complete?: boolean
  sources?: ChatAnswer["sources"]
  failed?: boolean
  /** Still being written: the answer streams in. */
  streaming?: boolean
}

const EXAMPLES = ["What's in this database?", "Which five orders have the highest total?", "How many customers are there per country?"]

/** Inline Markdown: **bold** and `code`. Built from React elements, never HTML. */
function inline(text: string, links: ReadonlySet<string>): ReactNode[] {
  return text.split(/(\*\*[^*]+\*\*|`[^`]+`|\[(?:Jira issue|Confluence page) [\w-]+\]\(https:\/\/[^\s)]+\))/g).map((part, i) => {
    // Only links verified by HexDB for this message or chat status are clickable. Arbitrary
    // URLs in user, provider or model text stay inert.
    const link = /^\[([^\]]+)\]\((https:\/\/[^\s)]+)\)$/.exec(part)
    if (link && links.has(link[2])) {
      return <a key={i} href={link[2]} target="_blank" rel="noopener noreferrer" className="text-foreground underline underline-offset-2">{link[1]}<IconExternalLink aria-hidden="true" className="ml-1 inline size-3" /></a>
    }
    if (part.startsWith("**") && part.endsWith("**") && part.length > 4) return <strong key={i}>{part.slice(2, -2)}</strong>
    if (part.startsWith("`") && part.endsWith("`") && part.length > 2) return <code key={i} className="bg-muted rounded px-1 font-mono text-[0.9em]">{part.slice(1, -1)}</code>
    return <Fragment key={i}>{part}</Fragment>
  })
}

/** The few Markdown blocks an answer uses: paragraphs, lists and pipe tables. */
function Answer({ text, links }: { text: string; links: ReadonlySet<string> }) {
  const blocks: ReactNode[] = []
  const lines = text.replace(/\r/g, "").split("\n")
  let i = 0
  while (i < lines.length) {
    const line = lines[i]
    if (!line.trim()) {
      i++
      continue
    }
    if (line.trim().startsWith("|")) {
      const rows: string[][] = []
      while (i < lines.length && lines[i].trim().startsWith("|")) {
        const cells = lines[i].trim().replace(/^\||\|$/g, "").split("|").map((c) => c.trim())
        if (!cells.every((c) => /^:?-+:?$/.test(c))) rows.push(cells)
        i++
      }
      const [head, ...body] = rows
      blocks.push(
        <div key={blocks.length} className="overflow-x-auto">
          <table className="my-1 text-sm">
            <thead>
              <tr>{head?.map((c, j) => <th key={j} className="border-b px-2 py-1 text-left font-medium">{inline(c, links)}</th>)}</tr>
            </thead>
            <tbody>
              {body.map((r, k) => (
                <tr key={k}>{r.map((c, j) => <td key={j} className="border-b px-2 py-1 align-top">{inline(c, links)}</td>)}</tr>
              ))}
            </tbody>
          </table>
        </div>,
      )
      continue
    }
    const bullet = /^\s*([-*]|\d+\.)\s+/
    if (bullet.test(line)) {
      const ordered = /^\s*\d+\./.test(line)
      const items: string[] = []
      while (i < lines.length && bullet.test(lines[i])) {
        items.push(lines[i].replace(bullet, ""))
        i++
      }
      const List = ordered ? "ol" : "ul"
      blocks.push(
        <List key={blocks.length} className={cn("my-1 ml-5 space-y-0.5", ordered ? "list-decimal" : "list-disc")}>
          {items.map((t, k) => <li key={k}>{inline(t, links)}</li>)}
        </List>,
      )
      continue
    }
    const para: string[] = []
    while (i < lines.length && lines[i].trim() && !bullet.test(lines[i]) && !lines[i].trim().startsWith("|")) {
      para.push(lines[i].replace(/^#+\s+/, ""))
      i++
    }
    blocks.push(<p key={blocks.length} className="my-1">{inline(para.join(" "), links)}</p>)
  }
  return <div className="text-sm leading-relaxed">{blocks}</div>
}

/** No connection chosen: a question then reads this lattice only. */
const LOCAL = ""

const NOT_READY: Record<Exclude<McpChoice["state"], "ready">, string> = {
  credential_needed: "not signed in",
  reconnect_needed: "has to be signed in again",
}

const AI_NAMES: Record<string, string> = { anthropic: "Anthropic", openai: "OpenAI", github: "GitHub Models", azure_openai: "Azure OpenAI", openai_compatible: "an OpenAI-compatible server" }

/** Why an external read gave nothing, for the person who asked. */
const FAILURES: Record<string, string> = {
  mcp_reauthorization_required: "its credential was refused or is missing",
  mcp_denied: "its credential doesn't allow this",
  mcp_throttled: "the provider is limiting requests",
  mcp_timeout: "it didn't answer in time",
  mcp_unavailable: "it couldn't be reached",
  mcp_invalid_response: "HexDB couldn’t verify the returned data",
  mcp_limit_reached: "its limit for now is used up",
  mcp_tool_changed: "the provider changed this tool, and an administrator has to review it",
  mcp_operation_not_approved: "an administrator hasn't approved this read",
  mcp_argument_refused: "this read is outside the approved scope",
  mcp_not_allowed: "you can't use this connection",
}

const isWebLink = (url: string) => /^https:\/\//i.test(url)

/** Where an answer's facts came from: this lattice and the other service, kept apart. */
function Sources({ sources, complete, names, content }: { sources: AnswerSource[]; complete: boolean; names: Map<string, string>; content: string }) {
  const local = [...new Set(sources.flatMap((s) => (s.kind === "local" && s.ok ? [s.tessellation ?? "this lattice"] : [])))]
  const external = [...new Map(sources.filter((s) => s.kind === "external").map((s) => [[s.connection, s.operation, s.resource, s.code].join("/"), s])).values()]
  return (
    <div className="mt-2 grid gap-1.5 border-t pt-2 text-xs">
      {!complete && sources.some((s) => !s.ok) && (
        <p className="text-destructive flex items-start gap-1.5" role="status">
          <IconAlertTriangle aria-hidden="true" className="mt-px size-3.5 shrink-0" /> Some results are missing.
        </p>
      )}
      {local.length > 0 && (
        <p className="text-muted-foreground">
          <span className="text-foreground font-medium">This lattice</span>: {local.join(", ")}
        </p>
      )}
      {external.map((s, i) => (
        <div key={i} className="text-muted-foreground grid gap-0.5">
          <p>
            <span className="text-foreground font-medium">{names.get(s.connection) ?? s.provider}</span>
            {s.resource ? ` · ${s.operation === "jira.board" ? "Jira board " : s.operation === "confluence.space" ? "Confluence space " : ""}${s.resource}` : ""}
            {s.ok ? (s.retrieved_at ? `, read ${new Date(s.retrieved_at).toLocaleString()}` : "") : ` · ${s.operation === "learn.search" && s.code === "mcp_argument_refused" ? "use search words from your question" : FAILURES[s.code ?? ""] ?? "its answer couldn't be used"}`}
          </p>
          {s.links.filter((l) => isWebLink(l.url) && !content.includes(`](${l.url})`)).map((l) => (
            <a key={l.url} href={l.url} target="_blank" rel="noopener noreferrer" className="hover:text-foreground inline-flex items-center gap-1 underline underline-offset-2">
              {l.title} <IconExternalLink className="size-3 shrink-0" aria-label="(opens in a new tab)" />
            </a>
          ))}
        </div>
      ))}
    </div>
  )
}

/** Ask Tess, the AI agent, about the data you can read. It looks things up with your permissions and nothing else. */
export function AskPage() {
  const [status, setStatus] = useState<ChatStatus | null>(null)
  const [statusError, setStatusError] = useState<string | null>(null)
  const [messages, setMessages] = useState<Message[]>([])
  const [question, setQuestion] = useState("")
  const [busy, setBusy] = useState(false)
  // null matches automatically, the empty string explicitly opts out.
  const [connection, setConnection] = useState<string | null>(null)
  // The lookup the AI is making now, while it streams.
  const [lookup, setLookup] = useState<string | null>(null)
  const transcript = useRef<HTMLDivElement>(null)
  const follow = useRef(true)
  const pinnedTop = useRef(0)
  const [showLatest, setShowLatest] = useState(false)
  const latest = () => {
    follow.current = true
    setShowLatest(false)
    const el = transcript.current
    if (el) {
      el.scrollTop = el.scrollHeight
      pinnedTop.current = el.scrollTop
    }
  }

  useEffect(() => {
    let active = true
    const refresh = () => {
      void api.chatStatus().then((next) => {
        if (!active) return
        setStatus(next)
        setStatusError(null)
      }, (e) => { if (active) setStatusError(errorMessage(e)) })
    }
    refresh()
    window.addEventListener("focus", refresh)
    return () => { active = false; window.removeEventListener("focus", refresh) }
  }, [])
  // Keep scrolling local to the transcript. Observe the viewport too so that
  // resizing the composer or keyboard keeps the last message above the input.
  useLayoutEffect(() => {
    const el = transcript.current
    if (!el) return
    const observer = new ResizeObserver(() => {
      if (follow.current && el.querySelector("[data-message]")) {
        el.scrollTop = el.scrollHeight
        pinnedTop.current = el.scrollTop
      }
    })
    observer.observe(el)
    return () => observer.disconnect()
  }, [])
  useLayoutEffect(() => {
    const el = transcript.current
    if (!el) return
    if (!messages.length) { el.scrollTop = 0; pinnedTop.current = 0; return }
    if (!follow.current) return
    // A chunk can arrive between a manual scroll and the next scroll event.
    if (el.scrollTop < pinnedTop.current - 1 && el.scrollHeight - el.clientHeight - el.scrollTop > 24) {
      follow.current = false
      setShowLatest(true)
      return
    }
    el.scrollTop = el.scrollHeight
    pinnedTop.current = el.scrollTop
  }, [messages, busy, lookup])

  const connections = status?.mcp_connections ?? []
  const links = new Set(connections.flatMap((c) => Object.values(c.links ?? {})))
  const allowed = connection === null ? connections : connections.filter((c) => c.id === connection)
  const context = pageContext(question, allowed, messages.at(-1)?.sources)
  const matches = context ? [context.source] : connection === null ? candidates(question, connections) : allowed
  const blocked = matches.length > 1 || matches.some((c) => c.state !== "ready")
  const chosen = !blocked ? matches[0] : undefined
  const ready = connections.filter((c) => c.state === "ready")
  const examples = [
    EXAMPLES[0],
    ...(ready.some((c) => c.operations?.includes("jira.board")) ? ["What are our open Jira issues?"] : []),
    ...(ready.some((c) => c.operations?.includes("confluence.space")) ? ["List our Confluence pages"] : []),
    ...(ready.some((c) => c.provider === "github") ? ["What’s the latest GitHub release?"] : []),
  ]
  const names = new Map(connections.map((c) => [c.id, c.label]))

  const send = async (text: string, selected?: McpChoice) => {
    const q = text.trim()
    if (!q || busy || (!selected && blocked)) return
    const submitted = !selected && context ? `${q} (Confluence page ${context.id})` : q
    latest()
    const history = messages.filter((m) => !m.failed).map((m) => ({ role: m.role, content: m.content }))
    setMessages((m) => [...m, { role: "user", content: q }, { role: "assistant", content: "", streaming: true }])
    setQuestion("")
    if (connection !== LOCAL) setConnection(null)
    setBusy(true)
    setLookup(null)
    // The answer in progress is always the last message.
    const update = (change: (last: Message) => Message) => setMessages((m) => [...m.slice(0, -1), change(m[m.length - 1])])
    try {
      const answer = await api.chatStream(submitted, history, selected?.id ?? chosen?.id ?? null, (event) => {
        if (event.kind === "text") {
          setLookup(null)
          update((last) => ({ ...last, content: last.content + event.text }))
        } else {
          // What came before a lookup was the AI thinking aloud, not the answer.
          setLookup(event.tool.startsWith("external_") ? (selected?.label ?? chosen?.label ?? "the external service") : event.tessellation ? `${event.tool} in ${event.tessellation}` : event.tool)
          update((last) => ({ ...last, content: "" }))
        }
      })
      update(() => ({ role: "assistant", content: answer.answer || "(no answer)", steps: answer.steps, complete: answer.complete, sources: answer.sources }))
      setStatus((s) => (s ? { ...s, left: answer.left, limits: answer.limits ?? s.limits } : s))
    } catch (e) {
      update(() => ({ role: "assistant", content: errorMessage(e), failed: true }))
    } finally {
      setBusy(false)
      setLookup(null)
    }
  }

  const left = status?.left
  const client = left?.client_today != null && (left.user_today == null || left.client_today <= left.user_today)
  const remaining = client ? left?.client_today : left?.user_today
  const daily = client ? status?.limits?.client_daily : status?.limits?.user_daily
  return (
    <div className="relative mx-auto flex min-h-0 w-full max-w-3xl min-w-0 flex-1 flex-col gap-3 overflow-hidden px-3 pb-3 sm:px-5 sm:pb-5">
      {connections.length > 0 && <div className="flex items-center justify-between gap-2 border-b pt-3 pb-2">
        <span className="text-muted-foreground truncate text-xs">{ready.length} {ready.length === 1 ? "source" : "sources"} ready</span>
        <SourceExplorer disabled={busy} onAsk={(id, q) => {
          const source = ready.find(s => s.id === id)
          if (source) void send(q,source)
          else setStatusError("This source changed. Refresh to check your access.")
        }} />
      </div>}
      {statusError && <p className="text-destructive text-sm">{statusError}</p>}
      {status && !status.enabled && (
        <Card className="mt-4 shrink-0 sm:mt-5">
          <CardContent className="text-muted-foreground text-sm">
            Tess isn't on yet. An administrator can choose an AI provider and turn Tess on in <SettingsLink topic="ai">Settings, AI and Tess</SettingsLink>.
          </CardContent>
        </Card>
      )}

      <div className="relative flex min-h-0 flex-1 flex-col">
      <div
        ref={transcript}
        role="log"
        aria-label="Conversation with Tess"
        className="flex min-h-0 flex-1 flex-col gap-3 overflow-y-auto overscroll-contain px-1 py-4 [overflow-anchor:none] [scrollbar-gutter:stable]"
        onScroll={(e) => {
          const el = e.currentTarget
          follow.current = el.scrollHeight - el.scrollTop - el.clientHeight < 24
          pinnedTop.current = el.scrollTop
          setShowLatest(!follow.current && messages.length > 0)
        }}
      >
        {messages.length === 0 && status?.enabled && (
          <div className="text-muted-foreground my-auto flex flex-col items-center gap-3 py-2 text-sm">
            <TessIcon full className="size-14 sm:size-16" />
            <div className="text-center">
              <p className="text-foreground text-lg font-medium">Hi, I'm Tess.</p>
              <p>Ask about this lattice{connections.length ? " or your connected sources" : ""}.</p>
            </div>
            <div className="mt-1 grid w-full max-w-lg gap-2 sm:grid-cols-2">
              {(examples.length > 1 && connection !== LOCAL ? examples : EXAMPLES).map((e) => {
                const targets = candidates(e, ready)
                const source = targets.length === 1 ? targets[0] : undefined
                return (
                  <button key={e} type="button" disabled={busy} className="group hover:bg-muted/50 hover:border-foreground/30 flex min-w-0 items-center justify-between gap-3 rounded-xl border p-3.5 text-left transition-colors"
                    onClick={() => {
                      if (targets.length > 1 || question.trim() || (connection && source?.id !== connection)) { setQuestion(e); if(connection !== LOCAL) setConnection(null) }
                      else void send(e, source)
                    }}>
                    <span className="grid gap-1">
                      <span className="text-xs">{source?.label ?? (targets.length > 1 ? "Choose a source" : "This lattice")}</span>
                      <span className="text-foreground text-sm leading-snug font-medium">{e}</span>
                    </span>
                    <IconArrowUpRight aria-hidden="true" className="group-hover:text-primary size-4 shrink-0" />
                  </button>
                )
              })}
            </div>
          </div>
        )}
        {messages
          .filter((m) => !(m.streaming && !m.content))
          .map((m, i) => (
            <div key={i} data-message className={cn("flex gap-2", m.role === "user" ? "justify-end" : "justify-start")}>
              {m.role === "assistant" && (
                <>
                  <TessIcon className="mt-1 size-7" thinking={m.streaming} />
                  <span className="sr-only">Tess:</span>
                </>
              )}
              <div
                className={cn(
                  "min-w-0 max-w-[88%] rounded-lg px-3 py-2 [overflow-wrap:anywhere]",
                  m.role === "user" ? "bg-primary text-primary-foreground text-sm" : "bg-muted",
                  m.failed && "border-destructive/40 bg-destructive/10 text-destructive border text-sm",
                )}
              >
                {m.role === "user" || m.failed ? <span className="whitespace-pre-wrap">{m.content}</span> : <Answer text={m.content} links={new Set([...links, ...(m.sources ?? []).flatMap((s) => s.kind === "external" && s.ok && s.provider === "atlassian" ? s.links.filter((l) => isWebLink(l.url)).map((l) => l.url) : [])])} />}
                {m.sources && <Sources content={m.content} sources={m.sources} complete={m.complete !== false} names={names} />}
                {m.steps && m.steps.length > 0 && (
                  <details className="text-muted-foreground mt-2 text-xs">
                    <summary className="cursor-pointer">
                      <IconTool className="mr-1 inline size-3" />
                      {m.steps.length} lookup{m.steps.length === 1 ? "" : "s"}
                    </summary>
                    <ul className="mt-1 space-y-1">
                      {m.steps.map((s, k) => (
                        <li key={k} className="font-mono break-all">
                          {s.ok ? "" : "✗ "}
                          {s.tool} {s.operation ? (s.resource ?? "") : JSON.stringify(s.input)}
                        </li>
                      ))}
                    </ul>
                  </details>
                )}
              </div>
            </div>
          ))}
        {busy && !messages.at(-1)?.content && (
          <div className="text-muted-foreground flex shrink-0 items-center gap-2 text-sm" role="status">
            <TessIcon className="size-7" thinking />
            {lookup ? `Tess is looking things up: ${lookup}…` : "Tess is thinking…"}
          </div>
        )}
      </div>
      {showLatest && <Button variant="outline" size="sm" className="absolute bottom-2 left-1/2 z-10 -translate-x-1/2 rounded-full shadow" onClick={latest}><IconArrowDown />Latest message</Button>}
      </div>

      <form
        className="bg-card flex max-h-[48dvh] min-w-0 shrink-0 flex-col gap-2 overflow-y-auto rounded-xl border p-3 shadow-sm sm:gap-3 sm:p-4"
        onSubmit={(e) => {
          e.preventDefault()
          void send(question)
        }}
      >
        <div className="flex gap-2">
          <textarea
            className="border-input bg-background focus-visible:ring-ring min-h-10 min-w-0 flex-1 resize-none rounded-md border px-3 py-2 text-sm focus-visible:ring-2 focus-visible:outline-none"
            rows={2}
            maxLength={status?.max_question_chars ?? 2000}
            placeholder={status?.enabled ? "Ask Tess about your data…" : "Tess is off"}
            disabled={!status?.enabled}
            readOnly={busy}
            value={question}
            onChange={(e) => setQuestion(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) {
                e.preventDefault()
                void send(question)
              }
            }}
            aria-label="Question for Tess"
          />
          <div className="flex flex-col gap-2">
            <Button type="submit" disabled={!status?.enabled || busy || blocked || !question.trim()} aria-label="Ask Tess">
              <IconSend />
            </Button>
            <Button type="button" variant="ghost" disabled={messages.length === 0 || busy} onClick={() => { latest(); setMessages([]) }} aria-label="Clear the conversation" title="Clear the conversation">
              <IconTrash />
            </Button>
          </div>
        </div>
        {connections.length > 0 && (
          <div className="grid min-w-0 gap-2 border-t pt-3">
            <div className="flex flex-wrap items-center gap-2 [&_button]:px-2 sm:[&_button]:px-3" role="group" aria-label="Source for this question">
              <span className="text-muted-foreground mr-1 hidden text-xs font-medium sm:inline">Sources</span>
              <Button type="button" size="sm" variant={connection === null ? "secondary" : "ghost"} aria-pressed={connection === null} disabled={busy} onClick={() => setConnection(null)}>Auto</Button>
              <Button type="button" size="sm" variant={connection === LOCAL ? "secondary" : "ghost"} aria-pressed={connection === LOCAL} disabled={busy} onClick={() => setConnection(LOCAL)}>Lattice only</Button>
              {connections.map((c) => (
                <Button key={c.id} type="button" size="sm" className="max-w-full" variant={chosen?.id === c.id ? "default" : "outline"} aria-pressed={chosen?.id === c.id}
                  title={scopeSummary(c)} disabled={busy || c.state !== "ready"} onClick={() => setConnection(connection === c.id ? null : c.id)}>
                  <span className="truncate">{c.label}{c.state !== "ready" ? ` · ${NOT_READY[c.state]}` : ""}</span>
                </Button>
              ))}
            </div>
            <div role="status" className="text-muted-foreground min-h-[3.75rem] min-w-0 text-xs leading-relaxed sm:min-h-10">
              {blocked ? (matches.length > 1 ? "More than one source matches. Choose one above for this question." : "This source needs a connection. Sign in or choose another source.") :
              chosen ? <>
                <p className="text-foreground truncate font-medium" title={scopeSummary(chosen)}>{chosen.label} · {context ? `Confluence page ${context.id}` : scopeSummary(chosen)}</p>
                <p>{chosen.provider === "microsoft-learn" || chosen.provider === "aws" ? "Search terms may go to this source." : "Only approved identifiers go to the source."} Results may go to {status?.ai_provider ? AI_NAMES[status.ai_provider] ?? status.ai_provider : "the lattice’s AI provider"}.</p>
              </> : connection === LOCAL ? "External reads are off." : "Auto selects a matching source as you type. Choose Lattice only to keep external reads off."}
            </div>
            {connections.filter((c) => c.state !== "ready" && c.auth === "oauth").map((c) => (
              <McpSignIn key={c.id} id={c.id} label={c.label} onDone={() => void api.chatStatus().then(setStatus, () => undefined)} />
            ))}
          </div>
        )}
        {remaining != null && (
          <div className="text-muted-foreground text-xs">
            <Badge variant="outline" className="max-w-full font-normal whitespace-normal" title={client ? "Daily allowance for this client address, shared by people using the same address." : "Daily allowance for this signed-in account."}>
              {formatNumber(remaining)}{daily ? ` of ${formatNumber(daily)}` : ""} tokens left today · resets at midnight UTC
              {status?.limits?.per_reply ? ` · ${formatNumber(status.limits.per_reply)} per AI reply` : ""}
            </Badge>
          </div>
        )}
      </form>
    </div>
  )
}

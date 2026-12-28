import { Fragment, useEffect, useRef, useState, type ReactNode } from "react"
import { IconAlertTriangle, IconExternalLink, IconSend, IconTool, IconTrash } from "@tabler/icons-react"

import { McpSignIn } from "@/components/mcp-sign-in"
import { TessIcon } from "@/components/tess-icon"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Card, CardContent } from "@/components/ui/card"
import { Label } from "@/components/ui/label"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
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
function inline(text: string): ReactNode[] {
  return text.split(/(\*\*[^*]+\*\*|`[^`]+`)/g).map((part, i) => {
    if (part.startsWith("**") && part.endsWith("**") && part.length > 4) return <strong key={i}>{part.slice(2, -2)}</strong>
    if (part.startsWith("`") && part.endsWith("`") && part.length > 2) return <code key={i} className="bg-muted rounded px-1 font-mono text-[0.9em]">{part.slice(1, -1)}</code>
    return <Fragment key={i}>{part}</Fragment>
  })
}

/** The few Markdown blocks an answer uses: paragraphs, lists and pipe tables. */
function Answer({ text }: { text: string }) {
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
              <tr>{head?.map((c, j) => <th key={j} className="border-b px-2 py-1 text-left font-medium">{inline(c)}</th>)}</tr>
            </thead>
            <tbody>
              {body.map((r, k) => (
                <tr key={k}>{r.map((c, j) => <td key={j} className="border-b px-2 py-1 align-top">{inline(c)}</td>)}</tr>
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
          {items.map((t, k) => <li key={k}>{inline(t)}</li>)}
        </List>,
      )
      continue
    }
    const para: string[] = []
    while (i < lines.length && lines[i].trim() && !bullet.test(lines[i]) && !lines[i].trim().startsWith("|")) {
      para.push(lines[i].replace(/^#+\s+/, ""))
      i++
    }
    blocks.push(<p key={blocks.length} className="my-1">{inline(para.join(" "))}</p>)
  }
  return <div className="text-sm leading-relaxed">{blocks}</div>
}

/** No connection chosen: a question then reads this lattice only. */
const LOCAL = "local"

const NOT_READY: Record<Exclude<McpChoice["state"], "ready">, string> = {
  credential_needed: "not signed in",
  reconnect_needed: "has to be signed in again",
}

/** Providers each user signs in to themselves. Elsewhere an administrator stores the credential. */
const SIGN_IN = new Set(["stripe", "notion", "sentry", "supabase", "linear"])

const AI_NAMES: Record<string, string> = { anthropic: "Anthropic", openai: "OpenAI", github: "GitHub Models", azure_openai: "Azure OpenAI", openai_compatible: "an OpenAI-compatible server" }

/** Why an external read gave nothing, for the person who asked. */
const FAILURES: Record<string, string> = {
  mcp_reauthorization_required: "its credential was refused or is missing",
  mcp_denied: "its credential doesn't allow this",
  mcp_throttled: "the provider is limiting requests",
  mcp_timeout: "it didn't answer in time",
  mcp_unavailable: "it couldn't be reached",
  mcp_limit_reached: "its limit for now is used up",
  mcp_tool_changed: "the provider changed this tool, and an administrator has to review it",
  mcp_operation_not_approved: "an administrator hasn't approved this read",
  mcp_argument_refused: "the request had words that aren't in your question",
  mcp_not_allowed: "you can't use this connection",
}

const isWebLink = (url: string) => /^https:\/\//i.test(url)

/** Where an answer's facts came from: this lattice and the other service, kept apart. */
function Sources({ sources, complete, names }: { sources: AnswerSource[]; complete: boolean; names: Map<string, string> }) {
  const local = [...new Set(sources.flatMap((s) => (s.kind === "local" && s.ok ? [s.tessellation ?? "this lattice"] : [])))]
  const external = sources.filter((s) => s.kind === "external")
  return (
    <div className="mt-2 grid gap-1.5 border-t pt-2 text-xs">
      {!complete && (
        <p className="text-destructive flex items-start gap-1.5" role="status">
          <IconAlertTriangle className="mt-px size-3.5 shrink-0" /> This answer is incomplete: something it needed couldn't be read.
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
            {s.resource ? ` (${s.resource})` : ""}
            {s.ok ? (s.retrieved_at ? `, read ${new Date(s.retrieved_at).toLocaleString()}` : "") : `: not read, ${FAILURES[s.code ?? ""] ?? "its answer couldn't be used"}`}
          </p>
          {s.links.filter((l) => isWebLink(l.url)).map((l) => (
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
  // Which external connection the next question may read through: none until someone picks one.
  const [connection, setConnection] = useState(LOCAL)
  // The lookup the AI is making now, while it streams.
  const [lookup, setLookup] = useState<string | null>(null)
  const end = useRef<HTMLDivElement>(null)

  useEffect(() => {
    api.chatStatus().then(setStatus, (e) => setStatusError(errorMessage(e)))
  }, [])
  useEffect(() => {
    // Braces: newer browsers return a Promise from scrollIntoView, which React would take for a cleanup function.
    end.current?.scrollIntoView({ behavior: "smooth", block: "end" })
  }, [messages, busy])

  const connections = status?.mcp_connections ?? []
  const chosen = connections.find((c) => c.id === connection)
  const names = new Map(connections.map((c) => [c.id, c.label]))

  const send = async (text: string) => {
    const q = text.trim()
    if (!q || busy) return
    const history = messages.filter((m) => !m.failed).map((m) => ({ role: m.role, content: m.content }))
    setMessages((m) => [...m, { role: "user", content: q }, { role: "assistant", content: "", streaming: true }])
    setQuestion("")
    setBusy(true)
    setLookup(null)
    // The answer in progress is always the last message.
    const update = (change: (last: Message) => Message) => setMessages((m) => [...m.slice(0, -1), change(m[m.length - 1])])
    try {
      const answer = await api.chatStream(q, history, chosen?.id ?? null, (event) => {
        if (event.kind === "text") {
          setLookup(null)
          update((last) => ({ ...last, content: last.content + event.text }))
        } else {
          // What came before a lookup was the AI thinking aloud, not the answer.
          setLookup(event.tool.startsWith("external_") ? (chosen?.label ?? "the external service") : event.tessellation ? `${event.tool} in ${event.tessellation}` : event.tool)
          update((last) => ({ ...last, content: "" }))
        }
      })
      update(() => ({ role: "assistant", content: answer.answer || "(no answer)", steps: answer.steps, complete: answer.complete, sources: answer.sources }))
      setStatus((s) => (s ? { ...s, left: answer.left } : s))
    } catch (e) {
      update(() => ({ role: "assistant", content: errorMessage(e), failed: true }))
    } finally {
      setBusy(false)
      setLookup(null)
    }
  }

  const left = status?.left
  const remaining = [left?.user_today, left?.client_today].filter((n): n is number => typeof n === "number")
  return (
    <div className="mx-auto flex w-full max-w-3xl flex-1 flex-col gap-4 p-4 lg:p-6">
      <p className="text-muted-foreground text-sm">
        Tess is this lattice's AI agent. It looks things up with your permissions, so it sees only what you can, and it answers only
        questions about this data{connections.length > 0 ? ", or about an external service you choose below" : ""}.
      </p>
      {statusError && <p className="text-destructive text-sm">{statusError}</p>}
      {status && !status.enabled && (
        <Card>
          <CardContent className="text-muted-foreground text-sm">
            Tess isn't available yet: an administrator turns the AI chat on (<code>ai.chat.enabled</code>) and sets up an AI provider on the
            Configuration page.
          </CardContent>
        </Card>
      )}

      <div className="flex flex-1 flex-col gap-3">
        {messages.length === 0 && status?.enabled && (
          <div className="text-muted-foreground flex flex-col items-center gap-3 py-10 text-sm">
            <TessIcon full className="size-20" />
            <div className="text-center">
              <p className="text-foreground text-lg font-medium">Hi, I'm Tess.</p>
              <p>Short for tessellation. What would you like to know about your data?</p>
            </div>
            <div className="flex flex-wrap justify-center gap-2">
              {EXAMPLES.map((e) => (
                <Button key={e} variant="outline" size="sm" onClick={() => void send(e)}>
                  {e}
                </Button>
              ))}
            </div>
          </div>
        )}
        {messages
          .filter((m) => !(m.streaming && !m.content))
          .map((m, i) => (
            <div key={i} className={cn("flex gap-2", m.role === "user" ? "justify-end" : "justify-start")}>
              {m.role === "assistant" && (
                <>
                  <TessIcon className="mt-1 size-7" thinking={m.streaming} />
                  <span className="sr-only">Tess:</span>
                </>
              )}
              <div
                className={cn(
                  "max-w-[85%] rounded-lg px-3 py-2",
                  m.role === "user" ? "bg-primary text-primary-foreground text-sm" : "bg-muted",
                  m.failed && "border-destructive/40 bg-destructive/10 text-destructive border text-sm",
                )}
              >
                {m.role === "user" || m.failed ? <span className="whitespace-pre-wrap">{m.content}</span> : <Answer text={m.content} />}
                {m.sources && <Sources sources={m.sources} complete={m.complete !== false} names={names} />}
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
        {busy && (
          <div className="text-muted-foreground flex items-center gap-2 text-sm" role="status">
            <TessIcon className="size-7" thinking />
            {lookup ? `Tess is looking things up: ${lookup}…` : messages[messages.length - 1]?.content ? "Tess is writing…" : "Tess is thinking…"}
          </div>
        )}
        <div ref={end} />
      </div>

      <form
        className="bg-background sticky bottom-0 flex flex-col gap-2 pb-2"
        onSubmit={(e) => {
          e.preventDefault()
          void send(question)
        }}
      >
        <div className="flex gap-2">
          <textarea
            className="border-input bg-background focus-visible:ring-ring min-h-10 flex-1 resize-none rounded-md border px-3 py-2 text-sm focus-visible:ring-2 focus-visible:outline-none"
            rows={2}
            maxLength={status?.max_question_chars ?? 2000}
            placeholder={status?.enabled ? "Ask Tess about your data…" : "Tess is off"}
            disabled={!status?.enabled || busy}
            value={question}
            onChange={(e) => setQuestion(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter" && !e.shiftKey) {
                e.preventDefault()
                void send(question)
              }
            }}
            aria-label="Question for Tess"
          />
          <div className="flex flex-col gap-2">
            <Button type="submit" disabled={!status?.enabled || busy || !question.trim()} aria-label="Ask Tess">
              <IconSend />
            </Button>
            <Button type="button" variant="ghost" disabled={messages.length === 0 || busy} onClick={() => setMessages([])} aria-label="Clear the conversation" title="Clear the conversation">
              <IconTrash />
            </Button>
          </div>
        </div>
        {connections.length > 0 && (
          <div className="grid gap-1">
            <div className="flex flex-wrap items-center gap-2">
              <Label htmlFor="ask-connection" className="text-xs">
                Also read from
              </Label>
              <Select value={chosen ? connection : LOCAL} disabled={busy} onValueChange={setConnection}>
                <SelectTrigger id="ask-connection" size="sm" className="w-64" aria-describedby="ask-connection-note">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value={LOCAL}>Nothing else (this lattice only)</SelectItem>
                  {connections.map((c) => (
                    <SelectItem key={c.id} value={c.id} disabled={c.state !== "ready"}>
                      {c.label}
                      {c.state !== "ready" ? ` (${NOT_READY[c.state]})` : ""}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </div>
            {connections
              .filter((c) => c.state !== "ready" && SIGN_IN.has(c.provider))
              .map((c) => (
                <p key={c.id} className="text-muted-foreground flex flex-wrap items-center gap-1 text-xs">
                  {c.label} needs you to sign in with your own account.
                  <McpSignIn id={c.id} label={c.label} onDone={() => void api.chatStatus().then(setStatus, () => undefined)} />
                </p>
              ))}
            <p id="ask-connection-note" className="text-muted-foreground text-xs">
              {chosen
                ? `Search words from your question may go to ${chosen.provider_name}. What it returns goes to the lattice's AI provider${status?.ai_provider ? ` (${AI_NAMES[status.ai_provider] ?? status.ai_provider})` : ""}, like the data it looks up here.`
                : "Questions read this lattice only."}
            </p>
          </div>
        )}
        {remaining.length > 0 && (
          <div className="text-muted-foreground text-xs">
            <Badge variant="outline" className="font-normal" title="Daily allowances reset at midnight UTC.">
              {formatNumber(Math.min(...remaining))} tokens left today · resets at midnight UTC
            </Badge>
          </div>
        )}
      </form>
    </div>
  )
}

import { useEffect, useMemo, useState } from "react"
import {
  IconAlertTriangle,
  IconArrowsExchange,
  IconBell,
  IconBrowser,
  IconChevronRight,
  IconCircleArrowUp,
  IconCloudUpload,
  IconFileSearch,
  IconGauge,
  IconHistory,
  IconLink,
  IconListCheck,
  IconLoader2,
  IconLogin2,
  IconMail,
  IconSearch,
  IconSparkles,
} from "@tabler/icons-react"

import { AlertChannelsCard } from "@/components/alert-channels-card"
import { ApprovalsCard } from "@/components/approvals-card"
import { AuditArchiveCard } from "@/components/audit-archive-card"
import { DigestCard } from "@/components/digest-card"
import { AiCard, AiEstimateCard } from "@/components/settings/ai-cards"
import { HexesCard, HistoryCard } from "@/components/settings/history-cards"
import { ScannerCard } from "@/components/settings/scanner-card"
import { SettingRow, type AnySetting } from "@/components/settings/setting-row"
import { Button } from "@/components/ui/button"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import { Checkbox } from "@/components/ui/checkbox"
import { Input } from "@/components/ui/input"
import { usePoll } from "@/hooks/use-poll"
import { api, errorMessage } from "@/lib/api"
import { score } from "@/lib/areas"
import { useAuth } from "@/lib/auth"
import { formatBytes } from "@/lib/format"
import { href, linkHandler, useQueryParam, useRoute } from "@/lib/router"
import { SETTINGS, TOPICS, type Topic } from "@/lib/settings-catalog"
import { toast } from "@/lib/toast"
import { cn } from "@/lib/utils"

const ICONS: Record<string, React.ComponentType<{ className?: string }>> = {
  email: IconMail,
  files: IconFileSearch,
  ai: IconSparkles,
  backups: IconCloudUpload,
  alerts: IconBell,
  signin: IconLogin2,
  sharing: IconLink,
  audit: IconListCheck,
  apps: IconBrowser,
  updates: IconCircleArrowUp,
  performance: IconGauge,
  replication: IconArrowsExchange,
  history: IconHistory,
}

const TECHNICAL = "hexdb-settings-technical"

/** Where a topic stands, in a few words. `todo`: worth setting up. */
type State = { text: string; todo?: boolean; good?: boolean }

/** All settings in one place: topics in plain words, the few that matter first, the rest under Advanced. */
export function SettingsPage() {
  const { me } = useAuth()
  // Demo mode lets others look; only administrators change anything, and only they see this server's own settings.
  const admin = !!me?.is_admin
  const readOnly = !admin
  const route = useRoute()
  const topic = TOPICS.find((t) => route === `/settings/${t.id}`)
  const find = useQueryParam("find")

  const config = usePoll(api.config, 10_000)
  const server = usePoll(() => (admin ? api.settings() : Promise.resolve(null)), 0, [admin])
  const status = usePoll(api.status, 15_000)
  const reviews = usePoll(() => (admin ? api.securityReviews() : Promise.resolve(null)), 0, [admin])

  const [draft, setDraft] = useState<Record<string, unknown>>({})
  const [note, setNote] = useState("")
  const [busy, setBusy] = useState(false)
  const [version, setVersion] = useState(0)
  const [search, setSearch] = useState("")
  const [technical, setTechnical] = useState(() => localStorage.getItem(TECHNICAL) === "1")

  const data = config.data
  const settings = useMemo(() => {
    const out = new Map<string, AnySetting>()
    for (const def of data?.schema ?? []) {
      // A setting newer than this list still shows, by the server's own words.
      const info = SETTINGS[def.key] ?? { topic: "apps", advanced: true, title: def.key, help: def.description }
      const saved = data?.lattice[def.key]
      out.set(def.key, {
        key: def.key,
        info,
        kind: def.kind,
        local: false,
        current: saved !== undefined ? saved : def.default,
        fallback: def.default,
        changed: saved !== undefined,
        needsRestart: false,
        waitingForRestart: false,
        details: def.description,
      })
    }
    for (const s of server.data?.settings ?? []) {
      const info = SETTINGS[s.key] ?? { topic: "performance", advanced: true, title: s.key, help: s.description, unit: s.unit }
      out.set(s.key, {
        key: s.key,
        info,
        kind: s.kind === "boolean" ? { type: "boolean" } : { type: "integer", min: s.min, max: s.max },
        local: true,
        current: s.saved ?? s.value,
        fallback: s.default,
        changed: s.saved !== null && s.saved !== undefined,
        needsRestart: !s.live,
        waitingForRestart: s.restart_required,
        details: s.description,
      })
    }
    return out
  }, [data, server.data])

  const changes = useMemo(
    () => Object.entries(draft).filter(([key, v]) => v !== undefined && settings.has(key) && (settings.get(key)!.kind.type === "secret" || JSON.stringify(v) !== JSON.stringify(settings.get(key)!.current))),
    [draft, settings],
  )
  const value = (key: string) => (draft[key] !== undefined ? draft[key] : settings.get(key)?.current)

  const reload = async () => {
    await Promise.all([config.refresh(), server.refresh(), status.refresh()])
    setVersion((v) => v + 1)
  }
  const save = async (entries: [string, unknown][]) => {
    const empty = entries.find(([key, v]) => v === "" && settings.get(key)!.kind.type === "integer")
    if (empty) {
      toast.error(`Enter a number for "${settings.get(empty[0])!.info.title}".`)
      return
    }
    const shared = entries.filter(([key]) => !settings.get(key)!.local)
    const own = entries.filter(([key]) => settings.get(key)!.local)
    setBusy(true)
    try {
      if (shared.length > 0) await api.saveConfig(Object.fromEntries(shared), { comment: note.trim() || undefined, base_version: data?.version })
      let restart = false
      if (own.length > 0) {
        // Saved one after the other: if the second fails, the first is no longer waiting to be saved.
        setDraft((d) => Object.fromEntries(Object.entries(d).filter(([key]) => settings.get(key)?.local)))
        const keys = new Set(own.map(([key]) => key))
        restart = (await api.saveSettings(Object.fromEntries(own) as Record<string, number | boolean | null>)).settings.some((s) => keys.has(s.key) && s.restart_required)
      }
      setDraft({})
      setNote("")
      toast.success(restart ? "Saved. Some of it takes effect when this server restarts." : "Saved.")
    } catch (e) {
      toast.error(errorMessage(e))
    } finally {
      await reload()
      setBusy(false)
    }
  }

  const scan = status.data?.storage.scan
  const states: Record<string, State | undefined> = useMemo(() => {
    const v = (key: string) => settings.get(key)?.current
    if (!data) return {}
    const provider = String(v("ai.provider") ?? "none")
    const clam = scan?.engines.find((e) => e.engine === "ClamAV")
    const channels = reviews.data?.alert_channels.length ?? 0
    const lost = data.hexes.filter((h) => h.status !== "active").length
    return {
      email: v("email.smtp_url") ? { text: "Set up", good: true } : { text: "Not set up", todo: true },
      files: scan === undefined ? undefined : !scan || scan.enabled === false ? { text: "Scanning is off", todo: true } : !clam ? { text: "ClamAV isn't set up", todo: true } : clam.reachable ? { text: "ClamAV is scanning", good: true } : { text: "ClamAV isn't answering", todo: true },
      ai: provider === "none" ? { text: "Off" } : { text: SETTINGS["ai.provider"].choices?.[provider] ?? provider, good: true },
      backups: v("backup.continuous.enabled") ? { text: "Copying to the cloud", good: true } : { text: "No cloud copy", todo: true },
      alerts: channels > 0 ? { text: `${channels} channel${channels === 1 ? "" : "s"} on`, good: true } : reviews.data ? { text: "No alert channels", todo: true } : undefined,
      signin: { text: v("oauth.issuer") ? "Passwords and your provider" : "Passwords" },
      sharing: { text: v("sharing.enabled") === false ? "Off" : "On" },
      audit: v("security.audit_archive.provider") === "none" ? { text: "No outside copy", todo: true } : { text: "Copied outside", good: true },
      performance: server.data?.restart_required ? { text: "Waiting for a restart", todo: true } : undefined,
      replication: { text: `${data.hexes.length - lost} server${data.hexes.length - lost === 1 ? "" : "s"}` },
      history: data.version > 0 ? { text: `Last changed ${new Date(data.time).toLocaleDateString()}` } : { text: "No changes yet" },
    }
  }, [data, settings, scan, reviews.data, server.data])

  // The server's own topics are for administrators.
  const topics = TOPICS.filter((t) => admin || !["performance", "replication", "updates"].includes(t.id))
  const results = useMemo(() => {
    if (!search.trim()) return []
    return [...settings.values()]
      .map((s) => ({ s, rank: score(search, s.info.title, `${s.info.help} ${s.info.words ?? ""} ${s.info.group ?? ""} ${s.key} ${s.key.replace(/[._]/g, " ")} ${s.details} ${TOPICS.find((t) => t.id === s.info.topic)?.title ?? ""}`) }))
      .filter((r) => r.rank > 0)
      .sort((a, b) => b.rank - a.rank)
      .slice(0, 12)
  }, [search, settings])

  const row = (s: AnySetting) => (
    <SettingRow
      key={s.key}
      setting={s}
      draft={draft[s.key]}
      onChange={(v) => setDraft((d) => ({ ...d, [s.key]: v }))}
      onReset={() => void save([[s.key, null]])}
      readOnly={readOnly || busy}
      technical={technical}
      found={find === s.key}
    />
  )

  return (
    <div className="flex flex-1 gap-8 p-4 lg:p-6">
      <nav aria-label="Settings topics" className="sticky top-6 hidden w-56 shrink-0 self-start lg:block">
        <ul className="grid gap-0.5">
          <li>
            <TopicLink to="/settings" active={!topic}>
              All settings
            </TopicLink>
          </li>
          {topics.map((t) => (
            <li key={t.id}>
              <TopicLink to={`/settings/${t.id}`} active={topic?.id === t.id} todo={states[t.id]?.todo}>
                {t.title}
              </TopicLink>
            </li>
          ))}
        </ul>
      </nav>
      <div className="flex min-w-0 max-w-4xl flex-1 flex-col gap-5">
        {config.error && <p className="text-destructive text-sm">{config.error.message}</p>}
        {data && !data.valid && (
          <p className="border-destructive/40 bg-destructive/10 flex items-center gap-2 rounded-md border px-3 py-2 text-sm">
            <IconAlertTriangle className="text-destructive size-4 shrink-0" /> The saved settings failed a check ({data.problem}). Open Change history and go back to an earlier version.
          </p>
        )}
        {readOnly && <p className="bg-muted rounded-md px-3 py-2 text-sm">This is a demo: you can look around, but only an administrator can change settings.</p>}

        {!topic && (
          <>
            <div className="relative">
              <IconSearch className="text-muted-foreground absolute top-1/2 left-3 size-5 -translate-y-1/2" />
              <Input className="h-12 pl-10 text-base md:text-base" placeholder="What do you want to change?" value={search} onChange={(e) => setSearch(e.target.value)} aria-label="Search settings" />
            </div>
            {search.trim() ? (
              <Card className="py-2">
                <CardContent className="px-2">
                  {results.length === 0 ? (
                    <p className="text-muted-foreground px-3 py-4 text-sm">Nothing matches "{search}". Try another word, or pick a topic.</p>
                  ) : (
                    results.map(({ s }) => <Result key={s.key} setting={s} />)
                  )}
                </CardContent>
              </Card>
            ) : (
              <div className="grid gap-3 sm:grid-cols-2">
                {topics.map((t) => (
                  <TopicCard key={t.id} topic={t} state={states[t.id]} />
                ))}
              </div>
            )}
          </>
        )}

        {topic && (
          <>
            <div>
              <a href={href("/settings")} onClick={linkHandler("/settings")} className="text-muted-foreground hover:text-foreground text-sm lg:hidden">
                ← All settings
              </a>
              <h2 className="text-xl font-semibold">{topic.title}</h2>
              <p className="text-muted-foreground mt-1 text-sm">{topic.blurb}</p>
            </div>
            {topic.id === "files" && data && status.data && (
              <ScannerCard scan={scan} scanning={settings.get("files.scanning")?.current !== false} address={String(settings.get("files.clamav_address")?.current ?? "")} readOnly={readOnly} onSaved={reload} />
            )}
            <TopicSettings topic={topic} settings={[...settings.values()]} value={value} row={row} find={find} server={status.data?.name} />
            {topic.id === "email" && admin && <TestEmail ready={!!settings.get("email.smtp_url")?.current && !!settings.get("email.from")?.current} />}
            {topic.id === "files" && !readOnly && <ApprovalsCard readOnly={readOnly} />}
            {topic.id === "alerts" && !readOnly && <AlertChannelsCard configured={reviews.data?.alert_channels ?? []} onSaved={() => void reload().then(() => reviews.refresh())} />}
            {topic.id === "alerts" && <DigestCard readOnly={readOnly} />}
            {topic.id === "audit" && <AuditArchiveCard readOnly={readOnly} />}
            {topic.id === "ai" && settings.get("ai.provider")?.current !== "none" && (
              <>
                <AiCard refreshKey={version} readOnly={readOnly} />
                <AiEstimateCard refreshKey={version} configured readOnly={readOnly} />
              </>
            )}
            {topic.id === "performance" && server.data && <DiskUse used={server.data.disk_used_bytes} limitMb={Number(settings.get("storage.disk_mb")?.current ?? 0)} />}
            {topic.id === "history" && (
              <>
                <HistoryCard refreshKey={version} readOnly={readOnly} onRolledBack={() => void reload()} />
                {data && <HexesCard config={data} />}
                {server.data && <ServerFile file={server.data.config_file} config={server.data.config} />}
              </>
            )}
            {topic.id !== "history" && (
              <label className="text-muted-foreground flex items-center gap-2 text-sm">
                <Checkbox
                  checked={technical}
                  onCheckedChange={(v) => {
                    setTechnical(v === true)
                    localStorage.setItem(TECHNICAL, v === true ? "1" : "0")
                  }}
                />
                Show technical names, for the command line and the API
              </label>
            )}
          </>
        )}

        {changes.length > 0 && (
          <div className="bg-card sticky bottom-4 z-20 mt-auto flex flex-wrap items-center gap-2 rounded-lg border p-3 shadow-lg" role="region" aria-label="Unsaved changes">
            <span className="text-sm font-medium">
              {changes.length} change{changes.length === 1 ? "" : "s"} not saved
            </span>
            <Input className="h-9 min-w-40 flex-1" placeholder="Add a note (optional)" value={note} onChange={(e) => setNote(e.target.value)} maxLength={500} aria-label="Note about this change" />
            <Button variant="ghost" disabled={busy} onClick={() => setDraft({})}>
              Discard
            </Button>
            <Button disabled={busy} onClick={() => void save(changes)}>
              {busy && <IconLoader2 className="animate-spin" />} Save
            </Button>
          </div>
        )}
      </div>
    </div>
  )
}

function TopicLink({ to, active, todo, children }: { to: string; active: boolean; todo?: boolean; children: React.ReactNode }) {
  return (
    <a
      href={href(to)}
      onClick={linkHandler(to)}
      aria-current={active ? "page" : undefined}
      className={cn("flex items-center justify-between gap-2 rounded-md px-3 py-2 text-sm", active ? "bg-muted font-medium" : "text-muted-foreground hover:bg-muted/60 hover:text-foreground")}
    >
      {children}
      {todo && <span className="size-2 shrink-0 rounded-full bg-amber-500" title="Not set up, or needs a look" />}
    </a>
  )
}

function TopicCard({ topic, state }: { topic: Topic; state?: State }) {
  const Icon = ICONS[topic.id]
  const to = `/settings/${topic.id}`
  return (
    <a href={href(to)} onClick={linkHandler(to)} className="bg-card hover:border-primary/60 focus-visible:ring-ring/50 flex gap-3 rounded-lg border p-4 outline-none focus-visible:ring-[3px] sm:last:odd:col-span-2">
      <Icon className="text-primary mt-0.5 size-5 shrink-0" />
      <span className="min-w-0 flex-1">
        <span className="block font-medium">{topic.title}</span>
        <span className="text-muted-foreground block text-sm">{topic.blurb}</span>
        {state && (
          <span className={cn("mt-1.5 flex items-center gap-1.5 text-sm", state.todo ? "text-amber-700 dark:text-amber-400" : "text-muted-foreground")}>
            <span className={cn("size-2 rounded-full", state.todo ? "bg-amber-500" : state.good ? "bg-status-good" : "bg-muted-foreground/50")} /> {state.text}
          </span>
        )}
      </span>
      <IconChevronRight className="text-muted-foreground size-4 shrink-0 self-center" />
    </a>
  )
}

function Result({ setting }: { setting: AnySetting }) {
  const { info, key } = setting
  const to = `/settings/${info.topic}?find=${encodeURIComponent(key)}`
  return (
    <a href={href(to)} onClick={linkHandler(to)} className="hover:bg-muted block rounded-md px-3 py-2.5">
      <span className="text-sm font-medium">{info.title}</span>
      <span className="text-muted-foreground text-sm"> · {TOPICS.find((t) => t.id === info.topic)?.title}</span>
      {info.help && <span className="text-muted-foreground block text-sm">{info.help}</span>}
    </a>
  )
}

/** A topic's settings: the main ones by group, then Advanced, closed. */
function TopicSettings({
  topic,
  settings,
  value,
  row,
  find,
  server,
}: {
  topic: Topic
  settings: AnySetting[]
  value: (key: string) => unknown
  row: (s: AnySetting) => React.ReactNode
  find: string | null
  server?: string
}) {
  const order = Object.keys(SETTINGS)
  const mine = settings.filter((s) => s.info.topic === topic.id && !s.info.card).sort((a, b) => order.indexOf(a.key) - order.indexOf(b.key))
  const shown = mine.filter((s) => s.key === find || !s.info.when || s.info.when(value))
  const main = shown.filter((s) => !s.info.advanced)
  const advanced = shown.filter((s) => s.info.advanced)
  const [open, setOpen] = useState(false)
  useEffect(() => setOpen(advanced.some((s) => s.key === find)), [topic.id, find]) // eslint-disable-line react-hooks/exhaustive-deps
  const groups = (list: AnySetting[]) => {
    const names = [...new Set(list.map((s) => `${s.local ? "1" : "0"}${s.info.group ?? ""}`))]
    return names.map((name) => ({ name, local: name[0] === "1", title: name.slice(1), rows: list.filter((s) => `${s.local ? "1" : "0"}${s.info.group ?? ""}` === name) }))
  }
  if (mine.length === 0) return null
  // On a lattice of several servers it matters which settings are for this one only.
  const only = (local: boolean) => local && <CardDescription>For this server only{server ? ` (${server})` : ""}. Set it on each server.</CardDescription>
  return (
    <>
      {groups(main).map((g) => (
        <Card key={g.name} className={cn("gap-0", g.title || g.local ? "pb-2" : "py-2")}>
          {(g.title || g.local) && (
            <CardHeader>
              {g.title && <CardTitle>{g.title}</CardTitle>}
              {only(g.local)}
            </CardHeader>
          )}
          <CardContent className="divide-y">{g.rows.map(row)}</CardContent>
        </Card>
      ))}
      {advanced.length > 0 && (
        <Card className="gap-0 py-0">
          <button type="button" aria-expanded={open} onClick={() => setOpen((o) => !o)} className="flex w-full items-center gap-2 px-6 py-4 text-left">
            <IconChevronRight className={cn("size-4 transition-transform", open && "rotate-90")} />
            <span className="font-medium">Advanced</span>
            <span className="text-muted-foreground text-sm">
              {advanced.length} more setting{advanced.length === 1 ? "" : "s"} most people never change
            </span>
          </button>
          {open && (
            <CardContent className="grid gap-4 border-t py-4">
              {groups(advanced).map((g) => (
                <section key={g.name}>
                  {g.title && <h3 className="text-sm font-semibold">{g.title}</h3>}
                  <div className="divide-y">{g.rows.map(row)}</div>
                </section>
              ))}
            </CardContent>
          )}
        </Card>
      )}
    </>
  )
}

function TestEmail({ ready }: { ready: boolean }) {
  const [busy, setBusy] = useState(false)
  const send = async () => {
    setBusy(true)
    try {
      toast.success(`Sent a test email to ${(await api.testEmail()).sent_to}.`)
    } catch (e) {
      toast.error(errorMessage(e))
    } finally {
      setBusy(false)
    }
  }
  return (
    <div className="flex flex-wrap items-center gap-3">
      <Button variant="outline" disabled={!ready || busy} onClick={() => void send()}>
        {busy ? <IconLoader2 className="animate-spin" /> : <IconMail />} Send me a test email
      </Button>
      {!ready && <span className="text-muted-foreground text-sm">Save a mail server and a sender first.</span>}
    </div>
  )
}

function DiskUse({ used, limitMb }: { used: number; limitMb: number }) {
  const share = limitMb > 0 ? Math.min(100, (used / (limitMb * 1024 * 1024)) * 100) : 0
  return (
    <p className="text-muted-foreground text-sm">
      This server's data uses {formatBytes(used)} of {formatBytes(limitMb * 1024 * 1024)} ({share < 1 ? "less than 1" : Math.round(share)}%).
    </p>
  )
}

/** Everything this server runs with, for support and for checking its config file. */
function ServerFile({ file, config }: { file: string | null; config: Record<string, unknown> }) {
  return (
    <details className="bg-card rounded-lg border px-6 py-4">
      <summary className="cursor-pointer font-medium">Everything this server is running with</summary>
      <p className="text-muted-foreground mt-2 text-sm">
        From its config file{file ? <> (<code>{file}</code>)</> : ""} and the settings saved here. Passwords and keys are hidden.
      </p>
      <pre className="bg-muted/50 mt-3 max-h-[32rem] overflow-auto rounded-md p-3 text-xs">{JSON.stringify(config, null, 2)}</pre>
    </details>
  )
}

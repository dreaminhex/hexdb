import { useEffect, useMemo, useRef, useState } from "react"
import { IconAdjustments, IconFileText, IconHexagon3d, IconSearch } from "@tabler/icons-react"

import { Dialog, DialogContent, DialogDescription, DialogTitle } from "@/components/ui/dialog"
import { api } from "@/lib/api"
import { AREAS, score } from "@/lib/areas"
import { has, useAuth, type Requirement } from "@/lib/auth"
import { href, navigate } from "@/lib/router"
import { SETTINGS, TOPICS } from "@/lib/settings-catalog"
import { cn } from "@/lib/utils"

interface Entry {
  to: string
  title: string
  /** Where it is, or what it's for. */
  where: string
  words: string
  kind: "page" | "setting" | "data"
}

const KIND_ICONS = { page: IconFileText, setting: IconAdjustments, data: IconHexagon3d }
/** Shown before anything is typed. */
const START = ["/files", "/documents", "/queries", "/users", "/settings/email", "/settings/files", "/settings/ai", "/settings/backups"]

/** One search for every page, every setting and every tessellation. Opens with Ctrl+K (or Cmd+K). */
export function FindAnything() {
  const { me } = useAuth()
  const settings = !!me && has(me, "view_config")
  const label = settings ? "Find a page or setting" : "Find a page"
  const [open, setOpen] = useState(false)
  const [typed, setTyped] = useState("")
  const [selected, setSelected] = useState(0)
  const [names, setNames] = useState<{ name: string; files: boolean }[]>([])
  const list = useRef<HTMLDivElement>(null)

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.ctrlKey || e.metaKey) && !e.shiftKey && !e.altKey && e.key.toLowerCase() === "k") {
        e.preventDefault()
        setOpen((o) => !o)
      }
    }
    window.addEventListener("keydown", onKey)
    return () => window.removeEventListener("keydown", onKey)
  }, [])
  useEffect(() => {
    if (!open) return
    setTyped("")
    setSelected(0)
    api.tessellations().then(
      (all) => setNames(all.map((t) => ({ name: t.name, files: t.kind === "files" }))),
      () => setNames([]),
    )
  }, [open])

  const entries = useMemo(() => {
    const out: Entry[] = []
    for (const area of AREAS) {
      for (const p of area.pages) {
        if (p.requires && !has(me, p.requires as Requirement)) continue
        out.push({ to: p.route, title: p.title, where: p.blurb || "All settings", words: `${p.words} ${area.title} ${p.blurb}`, kind: "page" })
      }
    }
    out.push({ to: "/account", title: "Your account", where: "Your password, two-step sign-in and API keys.", words: "password mfa two factor api key token profile", kind: "page" })
    if (has(me, "view_config")) {
      for (const t of TOPICS) out.push({ to: `/settings/${t.id}`, title: t.title, where: `Settings · ${t.blurb}`, words: `settings ${t.words}`, kind: "setting" })
      for (const [key, s] of Object.entries(SETTINGS)) {
        const topic = TOPICS.find((t) => t.id === s.topic)?.title ?? ""
        out.push({ to: `/settings/${s.topic}?find=${encodeURIComponent(key)}`, title: s.title, where: `Settings · ${topic}`, words: `${s.help} ${s.words ?? ""} ${s.group ?? ""} ${key} ${key.replace(/[._]/g, " ")}`, kind: "setting" })
      }
    }
    for (const { name, files } of names) {
      out.push({ to: `${files ? "/files" : "/documents"}?tessellation=${encodeURIComponent(name)}`, title: name, where: files ? "Open these files" : "Open these documents", words: "tessellation table", kind: "data" })
    }
    return out
  }, [me, names])

  const results = useMemo(() => {
    if (!typed.trim()) return START.flatMap((to) => entries.find((e) => e.to === to) ?? [])
    return entries
      .map((e) => ({ e, rank: score(typed, e.title, e.words) }))
      .filter((r) => r.rank > 0)
      .sort((a, b) => b.rank - a.rank)
      .slice(0, 10)
      .map((r) => r.e)
  }, [entries, typed])

  const go = (e: Entry) => {
    setOpen(false)
    navigate(e.to)
  }
  const move = (to: number) => {
    setSelected(to)
    list.current?.children[to]?.scrollIntoView({ block: "nearest" })
  }

  return (
    <>
      <button
        type="button"
        onClick={() => setOpen(true)}
        className="text-muted-foreground hover:text-foreground bg-muted/50 focus-visible:ring-ring/50 flex h-9 items-center gap-2 rounded-md border px-3 text-sm outline-none focus-visible:ring-[3px] md:w-64"
        aria-label={label}
      >
        <IconSearch className="size-4" />
        <span className="hidden flex-1 text-left md:inline">{label}</span>
        <kbd aria-hidden className="hidden rounded border px-1.5 text-xs md:inline">Ctrl K</kbd>
      </button>
      <Dialog open={open} onOpenChange={setOpen}>
        <DialogContent className="top-[12vh] max-w-xl translate-y-0 gap-0 overflow-hidden p-0 sm:max-w-xl" showCloseButton={false}>
          <DialogTitle className="sr-only">{label}</DialogTitle>
          <DialogDescription className="sr-only">Type a word, then choose a result with the arrow keys and Enter.</DialogDescription>
          <div className="flex items-center gap-3 border-b px-4">
            <IconSearch className="text-muted-foreground size-5" />
            <input
              autoFocus
              className="h-14 min-w-0 flex-1 bg-transparent text-base outline-none"
              placeholder={settings ? 'Try "clamav", "add user" or "backup"' : 'Try "files" or "trash"'}
              role="combobox"
              aria-expanded
              aria-controls="find-results"
              aria-activedescendant={results.length > 0 ? `find-${selected}` : undefined}
              aria-label={label}
              value={typed}
              onChange={(e) => {
                setTyped(e.target.value)
                setSelected(0)
              }}
              onKeyDown={(e) => {
                if (e.key === "ArrowDown" || e.key === "ArrowUp") {
                  e.preventDefault()
                  if (results.length > 0) move((selected + (e.key === "ArrowDown" ? 1 : results.length - 1)) % results.length)
                } else if (e.key === "Enter" && results[selected]) {
                  e.preventDefault()
                  go(results[selected])
                }
              }}
            />
          </div>
          <div ref={list} id="find-results" role="listbox" aria-label="Results" className="max-h-[60vh] overflow-y-auto p-2">
            {results.map((e, i) => {
              const Icon = KIND_ICONS[e.kind]
              return (
                <a
                  key={`${e.to}${e.title}`}
                  id={`find-${i}`}
                  role="option"
                  aria-selected={i === selected}
                  tabIndex={-1}
                  href={href(e.to)}
                  onMouseMove={() => i !== selected && setSelected(i)}
                  onClick={(event) => {
                    if (event.metaKey || event.ctrlKey || event.shiftKey) return
                    event.preventDefault()
                    go(e)
                  }}
                  className={cn("flex items-center gap-3 rounded-md px-3 py-2", i === selected && "bg-muted")}
                >
                  <Icon className="text-muted-foreground size-5 shrink-0" />
                  <span className="min-w-0">
                    <span className="block truncate text-sm font-medium">{e.title}</span>
                    <span className="text-muted-foreground block truncate text-xs">{e.where}</span>
                  </span>
                </a>
              )
            })}
            {results.length === 0 && <p className="text-muted-foreground px-3 py-6 text-center text-sm">Nothing matches "{typed}". Try another word.{!settings && " Settings can only be changed by an administrator."}</p>}
          </div>
        </DialogContent>
      </Dialog>
    </>
  )
}

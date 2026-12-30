import { useEffect, useRef } from "react"
import { IconAlertTriangle, IconKey } from "@tabler/icons-react"

import { Button } from "@/components/ui/button"
import { Checkbox } from "@/components/ui/checkbox"
import { Input } from "@/components/ui/input"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import type { ConfigDef, SecretInfo } from "@/lib/api"
import type { SettingInfo } from "@/lib/settings-catalog"
import { cn } from "@/lib/utils"

/** A setting from either place the server keeps them: shared by the lattice, or this server's own. */
export interface AnySetting {
  key: string
  info: SettingInfo
  kind: ConfigDef["kind"]
  /** This server only; the others are shared by every server. */
  local: boolean
  /** What's in effect, or saved and waiting for a restart. */
  current: unknown
  fallback: unknown
  /** Changed from the default (or, on this server, from its config file). */
  changed: boolean
  needsRestart: boolean
  waitingForRestart: boolean
  /** The server's own full description. */
  details: string
}

/** What tagging can send, with what each covers. */
const SEND_LABELS: Record<string, [string, string]> = {
  metadata: ["Details", "Name, folder, type, size and what's recorded in the file"],
  text: ["Text", "The words in Word, PowerPoint, Excel, OpenDocument and text files"],
  thumbnail: ["Small preview", "The file's thumbnail"],
  image: ["Whole image", "JPEG, PNG, GIF and WebP up to 4.5 MB"],
  video: ["Video frames", "A few frames from each H.264 video"],
  pdf: ["Whole PDF", "Up to 20 MB and 100 pages; Anthropic and OpenAI only"],
}

function isSecretInfo(v: unknown): v is SecretInfo {
  return typeof v === "object" && v !== null && (v as SecretInfo).set === true
}

export function Switch({ checked, onChange, label, disabled }: { checked: boolean; onChange: (v: boolean) => void; label: string; disabled?: boolean }) {
  return (
    <button
      type="button"
      role="switch"
      aria-checked={checked}
      aria-label={label}
      disabled={disabled}
      onClick={() => onChange(!checked)}
      className={cn(
        "focus-visible:ring-ring/50 relative inline-flex h-6 w-11 shrink-0 items-center rounded-full border transition-colors outline-none focus-visible:ring-[3px] disabled:opacity-60",
        checked ? "bg-primary border-primary" : "bg-muted border-input",
      )}
    >
      <span className={cn("size-4.5 rounded-full shadow transition-transform", checked ? "translate-x-5.5 bg-white" : "bg-muted-foreground translate-x-0.5")} />
    </button>
  )
}

function Control({ setting, draft, onChange, readOnly }: { setting: AnySetting; draft: unknown; onChange: (v: unknown) => void; readOnly: boolean }) {
  const { kind, info, key } = setting
  const current = draft !== undefined ? draft : setting.current
  const label = info.title
  switch (kind.type) {
    case "secret": {
      const saved = isSecretInfo(setting.current) ? setting.current : undefined
      if (draft === null) {
        return (
          <div className="flex items-center gap-2 text-sm">
            Will be removed
            <Button variant="outline" size="sm" className="h-8" onClick={() => onChange(undefined)}>
              Keep it
            </Button>
          </div>
        )
      }
      return (
        <div className="grid gap-1">
          <div className="flex gap-1.5">
            <Input
              type="password"
              autoComplete="new-password"
              placeholder={saved ? "Saved. Type to replace it" : (info.placeholder ?? "Not set")}
              value={typeof draft === "string" ? draft : ""}
              onChange={(e) => onChange(e.target.value === "" ? undefined : e.target.value)}
              aria-label={label}
              disabled={readOnly}
            />
            {saved && !readOnly && (
              <Button variant="ghost" size="sm" className="h-9" onClick={() => onChange(null)}>
                Remove
              </Button>
            )}
          </div>
          {saved && (
            <span className="text-muted-foreground flex items-center gap-1 text-xs">
              <IconKey className="size-3" /> Set by {saved.updated_by} on {new Date(saved.updated).toLocaleDateString()}
            </span>
          )}
        </div>
      )
    }
    case "boolean":
      return (
        <div className="flex items-center gap-2 text-sm sm:justify-end">
          <span className="text-muted-foreground">{current === true ? "On" : "Off"}</span>
          <Switch checked={current === true} onChange={onChange} label={label} disabled={readOnly} />
        </div>
      )
    case "choice":
      return (
        <Select value={String(current)} onValueChange={onChange} disabled={readOnly}>
          <SelectTrigger className="w-full" aria-label={label}>
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            {kind.choices.map((c) => (
              <SelectItem key={c} value={c}>
                {info.choices?.[c] ?? c}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
      )
    case "set": {
      const selected = Array.isArray(current) ? (current as string[]) : []
      return (
        <div className="grid gap-2">
          {kind.choices.map((c) => (
            <label key={c} className="flex items-start gap-2 text-sm">
              <Checkbox
                className="mt-0.5"
                checked={selected.includes(c)}
                disabled={readOnly}
                onCheckedChange={(v) => onChange(kind.choices.filter((x) => (x === c ? v === true : selected.includes(x))))}
              />
              <span>
                {SEND_LABELS[c]?.[0] ?? c}
                {SEND_LABELS[c] && <span className="text-muted-foreground block text-xs">{SEND_LABELS[c][1]}</span>}
              </span>
            </label>
          ))}
        </div>
      )
    }
    case "integer":
      return (
        <div className="flex items-center gap-2 sm:justify-end">
          <Input
            type="number"
            className="w-36 text-right tabular-nums"
            min={kind.min}
            max={kind.max}
            value={String(current ?? "")}
            onChange={(e) => onChange(e.target.value === "" ? "" : Number(e.target.value))}
            aria-label={info.unit ? `${label} (${info.unit})` : label}
            disabled={readOnly}
          />
          {info.unit && <span className="text-muted-foreground min-w-12 text-sm">{info.unit}</span>}
        </div>
      )
    default:
      return (
        <Input
          type={kind.type === "url" ? "url" : "text"}
          placeholder={info.placeholder ?? (key.endsWith("_url") ? "https://…" : "")}
          value={String(current ?? "")}
          onChange={(e) => onChange(e.target.value)}
          aria-label={label}
          disabled={readOnly}
        />
      )
  }
}

export function SettingRow({
  setting,
  draft,
  onChange,
  onReset,
  readOnly,
  technical,
  found,
}: {
  setting: AnySetting
  draft: unknown
  onChange: (v: unknown) => void
  onReset: () => void
  readOnly: boolean
  /** Also show the setting's key and the server's full description. */
  technical: boolean
  /** The search led here: scroll to it and mark it. */
  found: boolean
}) {
  const ref = useRef<HTMLDivElement>(null)
  useEffect(() => {
    if (found) ref.current?.scrollIntoView({ block: "center" })
  }, [found])
  const { info } = setting
  const edited = draft !== undefined
  return (
    <div ref={ref} className={cn("grid gap-x-8 gap-y-2 py-4 sm:grid-cols-[minmax(0,1fr)_minmax(0,20rem)] sm:items-center", found && "ring-primary bg-primary/5 -mx-3 rounded-md px-3 ring-1")}>
      <div className="min-w-0">
        <div className="flex flex-wrap items-center gap-x-2 text-sm font-medium">
          {info.title}
          {edited && <span className="text-primary text-xs font-normal">not saved yet</span>}
        </div>
        {info.help && <p className="text-muted-foreground mt-0.5 text-sm">{info.help}</p>}
        {info.warning && (
          <p className="mt-1 flex items-start gap-1.5 text-sm text-amber-700 dark:text-amber-400">
            <IconAlertTriangle className="mt-0.5 size-4 shrink-0" /> {info.warning}
          </p>
        )}
        {setting.waitingForRestart ? (
          <p className="text-status-warning mt-1 text-xs">Saved. It takes effect when this server restarts.</p>
        ) : (
          edited && setting.needsRestart && <p className="text-muted-foreground mt-1 text-xs">Takes effect when this server restarts.</p>
        )}
        {technical && (
          <p className="text-muted-foreground mt-1.5 text-xs">
            <code className="text-foreground">{setting.key}</code> {setting.details}
          </p>
        )}
        {setting.changed && !edited && !readOnly && setting.kind.type !== "secret" && (
          <button type="button" className="text-muted-foreground hover:text-foreground mt-1 text-xs underline underline-offset-2" onClick={onReset}>
            {setting.local ? "Undo: use the config file's value" : `Go back to the default${describe(setting)}`}
          </button>
        )}
      </div>
      <Control setting={setting} draft={draft} onChange={onChange} readOnly={readOnly} />
    </div>
  )
}

function describe({ fallback, info, kind }: AnySetting): string {
  if (kind.type === "boolean") return ` (${fallback ? "on" : "off"})`
  if (kind.type === "integer") return ` (${Number(fallback).toLocaleString()}${info.unit ? ` ${info.unit}` : ""})`
  if (kind.type === "choice") return ` (${info.choices?.[String(fallback)] ?? String(fallback)})`
  return ""
}
